//! Replay membership, structural equality and ranges on synthetic, typed rows.
use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};

fn bit(v: &Value) -> u8 {
    match v {
        Value::Null => 2,
        Value::Bool(b) => u8::from(*b),
        _ => panic!("expected nullable BOOL"),
    }
}

#[test]
#[ignore = "run by experiments/check_lean.py"]
fn replay_search() {
    let single = Table::with_types(&[("x", "FLOAT64")], vec![vec![Value::Float64(1.0)]]).unwrap();
    failures(&Database::with_tables([("t", single)]));
    let cells = [
        (".null", Value::Null),
        (".nan", Value::Float64(f64::NAN)),
        ("(.rank (-1))", Value::Float64(-1.0)),
        ("(.rank 0)", Value::Float64(-0.0)),
        ("(.rank 1)", Value::Float64(1.0)),
    ];
    let mut inputs = Vec::new();
    let mut rows = Vec::new();
    for (a, x) in &cells {
        for (b, y) in &cells {
            for (c, z) in &cells {
                inputs.push(format!("{a} {b} {c}"));
                rows.push(vec![
                    Value::Int64(rows.len() as i64),
                    x.clone(),
                    y.clone(),
                    z.clone(),
                ]);
            }
        }
    }
    let t = Table::with_types(
        &[
            ("id", "INT64"),
            ("x", "FLOAT64"),
            ("y", "FLOAT64"),
            ("z", "FLOAT64"),
        ],
        rows,
    )
    .unwrap();
    let db = Database::with_tables([("t", t)]);
    let sql = "SELECT id,
        x IN (y,z), x NOT IN (y,z),
        x IN UNNEST([y,z]), x NOT IN UNNEST([y,z]),
        x IN (SELECT y UNION ALL SELECT z), x NOT IN (SELECT y UNION ALL SELECT z),
        x IN UNNEST(CAST([] AS ARRAY<FLOAT64>)), x NOT IN UNNEST(CAST(NULL AS ARRAY<FLOAT64>)),
        x IN (SELECT y WHERE FALSE), x NOT IN (SELECT z WHERE FALSE),
        x BETWEEN y AND z, x NOT BETWEEN y AND z, (x < y OR x > z),
        STRUCT(x,y) = STRUCT(y,z), STRUCT(x,y) <> STRUCT(y,z),
        STRUCT(x,y) IN (STRUCT(y,z), STRUCT(x,x))
        FROM t ORDER BY id";
    let run = |q: &str| {
        let result = evaluate(q, &db, &EvalOptions::default()).unwrap();
        assert!(result.deterministic);
        assert_eq!(result.rows.len(), inputs.len());
        result.rows
    };
    let answers = run(sql);
    assert_eq!(answers, run(&sql.replace("FROM t", r#"FROM ${ref("t")}"#)));
    for (i, (source, row)) in inputs.into_iter().zip(answers).enumerate() {
        assert_eq!(row[0], Value::Int64(i as i64));
        let bits: Vec<_> = row[1..].iter().map(bit).collect();
        println!("SEARCH example : observed {source} = {bits:?} := by decide +kernel");
    }
}

// Include failures before and after a match. Use FLOAT64 throughout so the
// result is independent of coercion decisions.
fn failures(db: &Database) {
    let items = [
        ("x", "(some .isTrue)"),
        ("x + 1.0", "(some .isFalse)"),
        ("CAST(NULL AS FLOAT64)", "(some .unknown)"),
        ("1.0 / (x - x)", "none"),
    ];
    for null_left in [false, true] {
        let left = if null_left {
            "CAST(NULL AS FLOAT64)"
        } else {
            "x"
        };
        for (a, pa) in items {
            for (b, pb) in items {
                for (kind, rhs) in [
                    ("LIST", format!("({a},{b})")),
                    ("ARRAY", format!("UNNEST([{a},{b}])")),
                    ("QUERY", format!("(SELECT {a} UNION ALL SELECT {b})")),
                ] {
                    let sql = format!("SELECT {left} IN {rhs} FROM t");
                    let run = |q: &str| match evaluate(q, db, &EvalOptions::default()) {
                        Ok(result) => {
                            assert_eq!(result.rows.len(), 1);
                            match &result.rows[0][0] {
                                Value::Bool(true) => "some .isTrue",
                                Value::Bool(false) => "some .isFalse",
                                Value::Null => "some .unknown",
                                _ => panic!("expected nullable BOOL"),
                            }
                        }
                        Err(e) if e.is_runtime_error() => "none",
                        Err(e) => panic!("{sql}: {e:?}"),
                    };
                    let answer = run(&sql);
                    assert_eq!(answer, run(&sql.replace("FROM t", r#"FROM ${ref("t")}"#)));
                    let eager = kind != "LIST";
                    println!("EVAL{kind} example : run {eager} {null_left} [{pa},{pb}] = {answer} := by decide +kernel");
                }
            }
        }
    }
}

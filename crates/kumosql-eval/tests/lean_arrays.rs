//! Synthetic array replay for experiments/check_lean.py.
use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalType, Numeric, Table, Value};

fn db<const N: usize>(cols: [(&str, EvalType, Value); N]) -> Database {
    let (schema, row) = cols.into_iter().map(|(n, t, v)| ((n.into(), t), v)).unzip();
    Database::with_tables([("t", Table::new(schema, vec![row]))])
}

fn run(db: &Database, expr: &str) -> Result<Value, EvalFailure> {
    let read = |source: &str| {
        evaluate(
            &format!("SELECT {expr} FROM {source}"),
            db,
            &EvalOptions::default(),
        )
        .map(|mut result| {
            assert!(result.deterministic);
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].len(), 1);
            result.rows.remove(0).remove(0)
        })
    };
    let sql = read("t");
    assert_eq!(sql, read(r#"${ref("t")}"#), "{expr}");
    sql
}

fn number(v: &Value) -> i128 {
    match v {
        Value::Int64(i) => i128::from(*i),
        Value::Numeric(n) => n.scaled(),
        Value::Float64(f) if f.is_finite() && *f == f.trunc() => *f as i128,
        _ => panic!("expected a number"),
    }
}

fn output(db: &Database, expr: &str) -> String {
    match run(db, expr) {
        Ok(Value::Null) => ".null".into(),
        Ok(Value::Array(v)) => format!("(.val {:?})", v.iter().map(number).collect::<Vec<_>>()),
        Ok(Value::String(x)) => format!("(.val {:?})", x.as_bytes()),
        Ok(Value::Bytes(x)) => format!("(.val {x:?})"),
        Ok(v) => format!("(.val ({}))", number(&v)),
        Err(EvalFailure::RuntimeError(_)) => "(.fail .runtime)".into(),
        Err(EvalFailure::Unsupported(_)) => "(.fail .unsupported)".into(),
        Err(e) => panic!("{expr}: {e:?}"),
    }
}

fn outputs(db: &Database, fields: &[&str]) -> String {
    let values = fields
        .iter()
        .map(|expr| output(db, expr))
        .collect::<Vec<_>>();
    format!("[{}]", values.join(","))
}

fn int(i: Option<i64>) -> String {
    i.map_or_else(|| "none".into(), |x| format!("(some ({x}))"))
}

fn int_array(xs: Option<&[Option<i64>]>) -> (Value, String) {
    let Some(xs) = xs else {
        return (Value::Null, "none".into());
    };
    let items = xs
        .iter()
        .map(|x| x.map_or(Value::Null, Value::Int64))
        .collect();
    let terms = xs.iter().copied().map(int).collect::<Vec<_>>().join(",");
    (Value::Array(items), format!("(some [{terms}])"))
}

fn positions() {
    use EvalType::Int64;
    let arrays = [
        None,
        Some(&[][..]),
        Some(&[Some(7)]),
        Some(&[None]),
        Some(&[Some(1), None, Some(2)]),
        Some(&[Some(2), Some(1), Some(2), Some(4)]),
    ];
    let indices = [
        None,
        Some(i64::MIN),
        Some(-5),
        Some(-2),
        Some(-1),
        Some(0),
        Some(1),
        Some(3),
        Some(4),
        Some(i64::MAX),
    ];
    let ty = || EvalType::array(Int64);
    for xs in arrays {
        let (arr, a) = int_array(xs);
        let col = || ("a", ty(), arr.clone());
        let data = db([col()]);
        let out = outputs(
            &data,
            &[
                "ARRAY_LENGTH(a)",
                "ARRAY_FIRST(a)",
                "ARRAY_LAST(a)",
                "SAFE.ARRAY_FIRST(a)",
                "SAFE.ARRAY_LAST(a)",
            ],
        );
        println!("ENDS example : ArrayAccess.ends {a} = {out} := by decide +kernel");
        for ys in arrays {
            let (other, b) = int_array(ys);
            let data = db([col(), ("b", ty(), other)]);
            let out = outputs(
                &data,
                &[
                    "ARRAY_REVERSE(a)",
                    "ARRAY_CONCAT(a,b)",
                    "a || b",
                    "ARRAY_CONCAT(a,b,a)",
                ],
            );
            println!("CONCAT example : ArrayAccess.arrays {a} {b} = {out} := by decide +kernel");
        }
        for i in indices {
            let pos = || ("i", Int64, i.map_or(Value::Null, Value::Int64));
            let data = db([col(), pos()]);
            let out = outputs(
                &data,
                &[
                    "a[i]",
                    "a[OFFSET(i)]",
                    "a[ORDINAL(i)]",
                    "a[SAFE_OFFSET(i)]",
                    "a[SAFE_ORDINAL(i)]",
                ],
            );
            let p = int(i);
            println!("POSITION example : ArrayAccess.indices {a} {p} = {out} := by decide +kernel");
            for j in indices {
                let data = db([
                    col(),
                    pos(),
                    ("j", Int64, j.map_or(Value::Null, Value::Int64)),
                ]);
                let values = output(&data, "ARRAY_SLICE(a,i,j)");
                let len = output(&data, "ARRAY_LENGTH(ARRAY_SLICE(a,i,j))");
                println!("SLICE example : ArrayAccess.sliced {a} {p} {} = ({values},{len}) := by decide +kernel",int(j));
            }
        }
    }
}

fn floats(xs: Option<&[Option<f64>]>) -> (Value, String) {
    let Some(xs) = xs else {
        return (Value::Null, "none".into());
    };
    let items = xs
        .iter()
        .map(|x| x.map_or(Value::Null, Value::Float64))
        .collect();
    let terms = xs
        .iter()
        .map(|v| match v {
            None => ".null",
            Some(f) if f.is_nan() => ".nan",
            Some(f) if *f == 0.0 => "(.rank 0)",
            Some(1.0) => "(.rank 1)",
            _ => unreachable!(),
        })
        .collect::<Vec<_>>()
        .join(",");
    (Value::Array(items), format!("(some [{terms}])"))
}

fn predicates() {
    use EvalType::Float64;
    let nan = Some(f64::NAN);
    let mixed = [Some(1.0), None, nan];
    let twice = [nan, nan];
    let arrays = [
        None,
        Some(&[][..]),
        Some(&[None]),
        Some(&[None, None]),
        Some(&[Some(1.0)]),
        Some(&[Some(-0.0), Some(0.0)]),
        Some(&mixed),
        Some(&twice),
    ];
    for xs in arrays {
        for ys in arrays {
            for (probe, p) in [
                (None, ".null"),
                (nan, ".nan"),
                (Some(0.0), "(.rank 0)"),
                (Some(1.0), "(.rank 1)"),
            ] {
                let (left, a) = floats(xs);
                let (right, b) = floats(ys);
                let data = db([
                    ("a", EvalType::array(Float64), left),
                    ("b", EvalType::array(Float64), right),
                    ("x", Float64, probe.map_or(Value::Null, Value::Float64)),
                ]);
                let out = [
                    "ARRAY_IS_DISTINCT(a)",
                    "ARRAY_INCLUDES(a,x)",
                    "ARRAY_INCLUDES(a, v -> v = x)",
                    "ARRAY_INCLUDES_ANY(a,b)",
                    "ARRAY_INCLUDES_ALL(a,b)",
                ]
                .map(|expr| match run(&data, expr).unwrap() {
                    Value::Null => 2,
                    Value::Bool(b) => u8::from(b),
                    _ => unreachable!(),
                });
                println!("INCLUDES example : ArrayPredicates.observe {a} {b} {p} = {out:?} := by decide +kernel");
            }
        }
    }
}

fn ranges() {
    use EvalType::{Float64, Int64};
    let limit = Numeric::LIMIT - 1;
    let min = i128::from(i64::MIN);
    let max = i128::from(i64::MAX);
    let column = |kind: &EvalType, v: i128| match kind {
        Int64 => Value::Int64(v.try_into().unwrap()),
        Float64 => Value::Float64(v as f64),
        EvalType::Numeric => Value::Numeric(Numeric::from_scaled(v).unwrap()),
        _ => unreachable!(),
    };
    let emit = |kind: EvalType, tag: &str, a, b, s, length: bool| {
        let col = |name: &'static str, n| (name, kind.clone(), column(&kind, n));
        let data = db([col("a", a), col("b", b), col("s", s)]);
        let (operation, sql) = if length {
            ("plan", "ARRAY_LENGTH(GENERATE_ARRAY(a,b,s))")
        } else {
            ("generate", "GENERATE_ARRAY(a,b,s)")
        };
        let out = output(&data, sql);
        println!(
            "{tag} example : ArrayRange.{operation} ({a}) ({b}) ({s}) = {out} := by decide +kernel"
        );
    };
    for (ty, tag) in [
        (Int64, "INTSEQ"),
        (EvalType::Numeric, "NUMSEQ"),
        (Float64, "FLOATSEQ"),
    ] {
        for (a, b, s) in [
            (1, 9, 3),
            (9, 1, -3),
            (0, 0, 1),
            (7, 7, -5),
            (3, 1, 1),
            (1, 3, -1),
            (-4, 5, 2),
            (5, -4, -2),
            (0, 1, 0),
            (2, 2, 0),
        ] {
            emit(ty.clone(), tag, a, b, s, false);
        }
        for (a, b, s) in [
            (0, 15999, 1),
            (0, 16000, 1),
            (0, -15999, -1),
            (0, -16000, -1),
        ] {
            emit(ty.clone(), &format!("{tag}LIMIT"), a, b, s, true);
        }
    }
    for (a, b, s) in [
        (min, max, max),
        (max, min, min),
        (max - 1, max, 1),
        (min + 1, min, -1),
        (max, max, max),
        (min, min, min),
        (min, max, 1),
        (max, min, -1),
    ] {
        emit(Int64, "INTSEQ", a, b, s, false);
    }
    for (a, b, s) in [
        (-limit, limit, limit),
        (limit, -limit, -limit),
        (-limit, limit, 1),
        (limit, -limit, -1),
        (limit - 1, limit, 1),
        (-limit + 1, -limit, -1),
        (-limit, limit, limit - 1),
        (limit, -limit, -limit + 1),
    ] {
        emit(EvalType::Numeric, "NUMSEQ", a, b, s, false);
    }
    for (a, b, s) in [
        (-(1 << 52), 1 << 52, 1 << 52),
        (1 << 52, -(1 << 52), -(1 << 52)),
    ] {
        emit(Float64, "FLOATSEQ", a, b, s, false);
    }
    for s in [-1, 1] {
        for b in [-11, -1, 1, 11] {
            let data = db([
                ("a", Float64, Value::Float64(0.0)),
                ("b", Float64, Value::Float64(f64::from(b) / 4.0)),
                ("s", Float64, Value::Float64(f64::from(s))),
            ]);
            let out = output(&data, "GENERATE_ARRAY(a,b,s)");
            println!("ROUNDED example : ArrayRange.generate 0 (ArrayRange.rounded ({b}) 4 ({s})) ({s}) = {out} := by decide +kernel");
        }
    }
}

fn joins() {
    let arrays = [
        None,
        Some(&[][..]),
        Some(&[None]),
        Some(&[None, None]),
        Some(&[Some(""), Some("x"), None, Some("")]),
        Some(&[None, Some("雪"), Some("x"), None]),
    ];
    for (ty, tag) in [(EvalType::String, "STRJOIN"), (EvalType::Bytes, "BYTEJOIN")] {
        let text = |v: &str| {
            if ty == EvalType::Bytes {
                Value::Bytes(v.as_bytes().to_vec())
            } else {
                Value::String(v.to_owned())
            }
        };
        for xs in arrays {
            let (items, term) = if let Some(xs) = xs {
                let args = xs.iter().map(|v| v.map_or(Value::Null, text)).collect();
                let terms = xs
                    .iter()
                    .map(|v| {
                        v.map_or_else(|| "none".into(), |s| format!("(some {:?})", s.as_bytes()))
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                (Value::Array(args), format!("(some [{terms}])"))
            } else {
                (Value::Null, "none".into())
            };
            for sep in ["", ":π"] {
                let r = "ø";
                let data = db([
                    ("a", EvalType::array(ty.clone()), items.clone()),
                    ("d", ty.clone(), text(sep)),
                    ("r", ty.clone(), text(r)),
                    ("e", ty.clone(), text("")),
                ]);
                let out = outputs(
                    &data,
                    &[
                        "ARRAY_TO_STRING(a,d)",
                        "ARRAY_TO_STRING(a,d,e)",
                        "ARRAY_TO_STRING(a,d,r)",
                        "ARRAY_TO_STRING(a,d,NULL)",
                        "ARRAY_TO_STRING(a,NULL,r)",
                    ],
                );
                println!("{tag} example : ArrayText.observe {term} {:?} {:?} = {out} := by decide +kernel",sep.as_bytes(),r.as_bytes());
            }
        }
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_arrays() {
    positions();
    predicates();
    ranges();
    joins();
}

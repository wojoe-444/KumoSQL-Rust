//! Synthetic observations for the optional Lean rule studies. Only numbers, NULL
//! markers and runtime failure tags leave the evaluator.
use chrono::Datelike;
use kumosql_eval::{evaluate, evaluate_query, Database, EvalFailure, EvalOptions, Table, Value};
use kumosql_prover as bounded;
use kumosql_sql::{parse_query, BinaryOperator, Expr, GroupBy, GroupByItem, Literal, SetExpr};

fn scalar(expr: &str, ty: &str, input: Value) -> Option<Value> {
    let table = Table::with_types(&[("x", ty)], vec![vec![input]]).unwrap();
    let db = Database::with_tables([("t", table)]);
    let sql = format!("SELECT {expr} FROM t");
    match evaluate(&sql, &db, &EvalOptions::default()) {
        Ok(r) => {
            assert_eq!((r.rows.len(), r.rows[0].len()), (1, 1));
            Some(r.rows[0][0].clone())
        }
        Err(EvalFailure::RuntimeError(_)) => None,
        Err(_) => panic!("scalar fixture declined"),
    }
}

// The outer option distinguishes runtime failure from a successful SQL NULL.
fn outcome(v: Option<Value>) -> String {
    match v {
        None => "none".into(),
        Some(Value::Null) => "some none".into(),
        Some(Value::Int64(n)) => format!("some (some ({n}))"),
        Some(Value::Date(d)) => format!("some (some ({}, {}, {}))", d.year(), d.month(), d.day()),
        _ => panic!("unexpected scalar type"),
    }
}

// Keep the bounded evaluator's current behavior visible separately. Its
// overly strict cutoff is a known discrepancy, not the reference semantics.
fn bounded_cast(expr: &str, x: Option<f64>) -> String {
    use bounded::Value as V;
    let mut db = bounded::Database::new();
    db.insert(
        "t",
        bounded::Table {
            columns: vec!["x".into()],
            rows: vec![vec![x.map_or(V::Null, V::Float)]],
        },
    );
    match bounded::evaluate_sql(&format!("SELECT {expr} FROM t"), &db) {
        Ok(r) => {
            assert_eq!(r.rows.len(), 1);
            match r.rows[0].as_slice() {
                [V::Int(n)] => outcome(Some(Value::Int64(*n))),
                [V::Null] => outcome(Some(Value::Null)),
                _ => panic!("unexpected bounded cast result"),
            }
        }
        Err(bounded::EvalError::Runtime(msg)) if msg == "cast overflow" => outcome(None),
        Err(_) => panic!("bounded cast fixture declined"),
    }
}

fn casts() {
    let edge = (2.0_f64.powi(63)).to_bits();
    let mut values = vec![
        0.0,
        -0.0,
        0.5,
        -0.5,
        1.5,
        -1.5,
        9.21e18,
        -9.21e18,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(1),
    ];
    for bits in [edge - 1, edge, edge + 1] {
        let n = f64::from_bits(bits);
        values.extend([n, -n]);
    }
    for input in values.into_iter().map(Some).chain([None]) {
        let bits = input.map_or("none".into(), |v| format!("(some {})", v.to_bits()));
        let x = input.map_or(Value::Null, Value::Float64);
        for (safe, expr) in [(false, "CAST(x AS INT64)"), (true, "SAFE_CAST(x AS INT64)")] {
            let observed = outcome(scalar(expr, "FLOAT64", x.clone()));
            println!(
                "CAST64 example : RuleReplay.cast {safe} {bits} = {observed} := by decide +kernel"
            );
            let bounded = bounded_cast(expr, input);
            println!("BOUNDED64 example : RuleReplay.boundedCast {safe} {bits} = {bounded} := by decide +kernel");
        }
    }
}

fn dates() {
    for (part, n) in [("day", i64::MIN), ("month", i64::MAX)] {
        for (safe, prefix) in [(false, ""), (true, "SAFE.")] {
            let expr = format!("{prefix}DATE_ADD(DATE '2024-01-01', INTERVAL x {part})");
            let observed = outcome(scalar(&expr, "INT64", Value::Int64(n)));
            println!("EXTREME example : RuleReplay.extreme {safe} .{part} ({n}) = {observed} := by decide +kernel");
        }
    }

    for (y, m, d) in [
        (2023, 1, 31),
        (2024, 1, 31),
        (2024, 1, 15),
        (1900, 1, 29),
        (2000, 1, 29),
        (9999, 12, 1),
    ] {
        for (twice, expr) in [
            (false, "DATE_ADD(x, INTERVAL 2 MONTH)"),
            (
                true,
                "DATE_ADD(DATE_ADD(x, INTERVAL 1 MONTH), INTERVAL 1 MONTH)",
            ),
        ] {
            let observed = outcome(scalar(expr, "DATE", Value::date(y, m, d)));
            println!("MONTHS example : RuleReplay.dates {twice} .month (some ({y}, {m}, {d})) 1 1 = {observed} := by decide +kernel");
        }
    }

    for (date, a, b) in [
        (Value::date(2024, 2, 28), 1, 1),
        (Value::date(9999, 12, 29), 1, 1),
        (Value::date(9999, 12, 30), 1, 1),
        (Value::date(9999, 12, 31), 1, -1),
        (Value::date(1, 1, 1), -1, 1),
        (Value::date(1, 1, 2), -1, -1),
        (Value::Null, 1, 1),
    ] {
        let input = match &date {
            Value::Date(d) => format!("(some ({}, {}, {}))", d.year(), d.month(), d.day()),
            Value::Null => "none".into(),
            _ => unreachable!(),
        };
        for (twice, expr) in [
            (false, format!("DATE_ADD(x, INTERVAL {} DAY)", a + b)),
            (
                true,
                format!("DATE_ADD(DATE_ADD(x, INTERVAL {a} DAY), INTERVAL {b} DAY)"),
            ),
        ] {
            let observed = outcome(scalar(&expr, "DATE", date.clone()));
            println!("DAYS example : RuleReplay.dates {twice} .day {input} ({a}) ({b}) = {observed} := by decide +kernel");
        }
    }
}

const COLUMNS: [(&str, &str); 2] = [("k", "INT64"), ("v", "INT64")];

// Resolve only bare names against this single synthetic table. Never assign a
// default slot to an unsupported expression or an unknown name.
fn slot(expr: &Expr) -> usize {
    let Expr::Identifier(id) = expr else {
        panic!("expected bare name")
    };
    COLUMNS
        .iter()
        .position(|(name, _)| id.value == *name)
        .unwrap()
}

fn nullable(k: Option<i64>) -> String {
    k.map_or("none".into(), |i| format!("some ({i})"))
}

fn having() {
    for predicate in ["k = 1", "k IS NULL"] {
        let sql = format!("SELECT k, COUNT(*), SUM(v) FROM t GROUP BY k HAVING {predicate}");
        let original = parse_query(&sql).unwrap();
        let mut moved = original.clone();
        let SetExpr::Select(s) = &mut moved.body else {
            unreachable!()
        };
        let Some(GroupBy::Items(keys)) = &s.group_by else {
            unreachable!()
        };
        let [GroupByItem::Expr(key)] = keys.as_slice() else {
            unreachable!()
        };
        let group = slot(key);
        let (arg, test) = match s.having.as_ref().unwrap() {
            Expr::IsNull {
                expr,
                negated: false,
            } => (slot(expr), "none".into()),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } => {
                let Expr::Literal(Literal::Int(n)) = right.as_ref() else {
                    unreachable!()
                };
                (slot(left), nullable(Some(n.parse().unwrap())))
            }
            _ => panic!("unexpected predicate"),
        };
        s.where_clause = s.having.take();
        assert_eq!(
            moved,
            parse_query(&format!(
                "SELECT k, COUNT(*), SUM(v) FROM t WHERE {predicate} GROUP BY k"
            ))
            .unwrap()
        );
        for rows in [
            vec![],
            vec![(Some(1), 3), (None, 2), (Some(1), 3), (Some(0), 1)],
            vec![(None, i64::MAX), (None, 1), (Some(1), 4)],
            vec![(None, 7), (Some(1), 1), (Some(1), i64::MAX)],
        ] {
            let input: Vec<_> = rows
                .iter()
                .map(|&(k, v)| format!("({}, {v})", nullable(k)))
                .collect();
            let data = rows
                .into_iter()
                .map(|(k, v)| vec![k.map_or(Value::Null, Value::Int64), Value::Int64(v)])
                .collect();
            let db = Database::with_tables([("t", Table::with_types(&COLUMNS, data).unwrap())]);
            for (pushed, query) in [(false, &original), (true, &moved)] {
                let observed = match evaluate_query(query, &db, &EvalOptions::default()) {
                    Ok(r) => {
                        let result: Vec<_> = r
                            .rows
                            .iter()
                            .map(|row| {
                                let [k, Value::Int64(n), Value::Int64(sum)] = row.as_slice() else {
                                    panic!("bad aggregate payload")
                                };
                                let k = match k {
                                    Value::Null => None,
                                    Value::Int64(k) => Some(*k),
                                    _ => panic!("bad group key"),
                                };
                                format!("({}, [some {n}, some {sum}])", nullable(k))
                            })
                            .collect();
                        format!("some (.ok [{}])", result.join(", "))
                    }
                    Err(EvalFailure::RuntimeError(msg)) if msg == "int64 overflow" => {
                        "some (.error .overflow)".into()
                    }
                    Err(_) => panic!("grouped fixture declined"),
                };
                println!("GROUPS example : RuleReplay.groups {pushed} {group} {arg} ({test}) [{}] = {observed} := by decide +kernel", input.join(", "));
            }
        }
    }
}

#[test]
#[ignore = "run by experiments/check_lean.py"]
fn replay_rule_boundaries() {
    casts();
    dates();
    having();
}

//! Replay only synthetic values and order-class IDs. No SQL enters Lean.
use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};
use kumosql_googlesql_fixtures::{sample::load_sample, Value as Printed};
use std::collections::BTreeMap;

fn value(x: &Printed) -> Value {
    match x {
        Printed::Null => Value::Null,
        Printed::Int(i) => Value::Int64((*i).try_into().unwrap()),
        Printed::Bool(b) => Value::Bool(*b),
        Printed::String(t) => Value::String(t.clone()),
        Printed::Bytes(b) => Value::Bytes(b.clone()),
        _ => panic!("unexpected rank fixture type"),
    }
}

fn boolean(x: &Value) -> usize {
    match x {
        Value::Null => 0,
        Value::Bool(false) => 1,
        Value::Bool(true) => 2,
        _ => panic!("expected a nullable boolean"),
    }
}

// Within each partition, order peer groups using the projected keys.
// The sample's integer keys are positive. Zero sorts NULL first for ASC,
// and negating the other keys puts NULL last for the DESC component.
fn order_key<'a>(case: &str, columns: &'a [Value]) -> (usize, Option<&'a [u8]>, i64) {
    let number = |x: &Value| match x {
        Value::Null => 0,
        Value::Int64(i) if *i > 0 => *i,
        _ => panic!("unexpected rank key"),
    };
    match (case, columns) {
        ("rank_bool", [b]) => (0, None, boolean(b) as i64),
        ("rank_int64", [b, i]) => (boolean(b), None, number(i)),
        ("rank_str_int64", [Value::String(t), i]) => (0, Some(t.as_bytes()), -number(i)),
        ("rank_str_int64", [Value::Null, i]) => (0, None, -number(i)),
        ("rank_bytes", [Value::Bytes(b)]) => (0, Some(b), 0),
        ("rank_bytes", [Value::Null]) => (0, None, 0),
        _ => panic!("unexpected rank projection"),
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn google_rank() {
    let file = load_sample()
        .unwrap()
        .into_iter()
        .find(|f| f.stem == "analytic_rank")
        .unwrap();
    let mut db = Database::new();
    for (table, columns) in [
        (
            "TestTable",
            vec![
                ("bool_val", "BOOL"),
                ("int64_val", "INT64"),
                ("str_val", "STRING"),
            ],
        ),
        ("TableDateTimeBytes", vec![("bytes_val", "BYTES")]),
    ] {
        let input = file
            .tables()
            .into_iter()
            .find(|t| t.name == table)
            .unwrap()
            .contents
            .unwrap();
        let projection: Vec<_> = columns
            .iter()
            .map(|(name, _)| {
                input
                    .columns
                    .iter()
                    .position(|c| c.name.as_deref() == Some(*name))
                    .unwrap()
            })
            .collect();
        let rows = input
            .rows
            .iter()
            .map(|r| projection.iter().map(|&i| value(&r[i])).collect())
            .collect();
        db.add(table, Table::with_types(&columns, rows).unwrap());
    }
    for name in ["rank_bool", "rank_int64", "rank_str_int64", "rank_bytes"] {
        let case = file
            .cases
            .iter()
            .find(|c| c.name.as_deref() == Some(name))
            .unwrap();
        let actual = evaluate(&case.sql, &db, &EvalOptions::default())
            .unwrap_or_else(|_| panic!("failed rank case {name}"));
        let mut expected: Vec<Vec<Value>> = case
            .expected_rows()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.iter().map(value).collect())
            .collect();
        let mut partitions = BTreeMap::new();
        for row in &actual.rows {
            // Unknown order. Remove one whole occurrence at a time, including
            // the projected keys, so neither duplicates nor NULLs disappear.
            let at = expected
                .iter()
                .position(|r| r == row)
                .expect("rank row mismatch");
            expected.swap_remove(at);
            let (Value::Int64(rank), keys) = row.split_last().unwrap() else {
                panic!("rank must be an integer");
            };
            let (partition, text, number) = order_key(name, keys);
            partitions
                .entry(partition)
                .or_insert_with(Vec::new)
                .push(((text, number), *rank));
        }
        assert!(expected.is_empty());
        for mut rows in partitions.into_values() {
            rows.sort_by_key(|r| r.0);
            let groups: Vec<_> = rows
                .chunk_by(|a, b| a.0 == b.0)
                .enumerate()
                .flat_map(|(id, peers)| std::iter::repeat_n(id, peers.len()))
                .collect();
            let ranks: Vec<_> = rows.iter().map(|r| r.1).collect();
            println!("LEAN example : Numbering.ranks {groups:?} = {ranks:?} := by decide");
        }
    }
}

fn option_int(x: &Value) -> String {
    match x {
        Value::Null => "none".to_owned(),
        Value::Int64(i) => format!("some ({i})"),
        _ => panic!("expected a nullable integer"),
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn navigation_and_frames() {
    let values = [
        Value::Int64(3),
        Value::Null,
        Value::Int64(-4),
        Value::Null,
        Value::Int64(7),
    ];
    let rows = values
        .iter()
        .enumerate()
        .map(|(i, x)| vec![Value::Int64(i as i64), x.clone()])
        .collect();
    let db = Database::with_tables([(
        "a",
        Table::with_types(&[("id", "INT64"), ("x", "INT64")], rows).unwrap(),
    )]);
    let input = values.iter().map(option_int).collect::<Vec<_>>().join(", ");
    for source in ["a", r#"${ref("a")}"#] {
        for d in [0, 1, 2, 3, 4, 5, 6, 4294967296, i64::MAX] {
            let b = d.max(1);
            let sql = format!(
                "SELECT
                LEAD(x, {d}, -1) OVER (ORDER BY id),
                LAG(x, {d}, -2) OVER (ORDER BY id),
                COUNT(*) OVER (ORDER BY id ROWS BETWEEN {d} FOLLOWING AND UNBOUNDED FOLLOWING),
                COUNT(*) OVER (ORDER BY id ROWS BETWEEN {d} PRECEDING AND {d} FOLLOWING),
                NTILE({b}) OVER (ORDER BY id)
                FROM {source} ORDER BY id"
            );
            let actual = evaluate(&sql, &db, &EvalOptions::default()).expect("synthetic window");
            let results = actual
                .rows
                .iter()
                .map(|row| {
                    let [lead, lag, Value::Int64(tail), Value::Int64(around), Value::Int64(tile)] =
                        row.as_slice()
                    else {
                        panic!("unexpected window result");
                    };
                    format!(
                        "({}, {}, {tail}, {around}, {tile})",
                        option_int(lead),
                        option_int(lag)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "LEAN example : WindowReplay.observed [{input}] {d} {b} = [{results}] := by decide"
            );
        }
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn numeric_range() {
    // Valid decimal keys, but the two outer mathematical endpoints
    // exceed the signed i128 interval at NUMERIC's scale.
    let amount = 90_000_000_000_000_000_000_000_000_000_i128;
    let keys = [-amount, 0, 0, amount];
    let input = keys.map(|k| format!("NUMERIC '{k}'")).join(", ");
    let scaled = keys.map(|k| k * kumosql_eval::Numeric::ONE);
    for direction in ["ASC", "DESC"] {
        let sql = format!(
            "SELECT COUNT(*) OVER (ORDER BY x {direction} RANGE BETWEEN NUMERIC '{amount}' PRECEDING AND CURRENT ROW),
                    COUNT(*) OVER (ORDER BY x {direction} RANGE BETWEEN CURRENT ROW AND NUMERIC '{amount}' FOLLOWING)
             FROM UNNEST([{input}]) AS x ORDER BY x {direction}"
        );
        let actual =
            evaluate(&sql, &Database::new(), &EvalOptions::default()).expect("numeric window");
        let counts = actual
            .rows
            .iter()
            .map(|row| match row.as_slice() {
                [Value::Int64(a), Value::Int64(b)] => (*a, *b),
                _ => panic!("unexpected range result"),
            })
            .collect::<Vec<_>>();
        // This input is symmetric. Reversing and negating produces the same ordered keys.
        println!(
            "LEAN example : WindowReplay.ranges {scaled:?} {} = {counts:?} := by decide",
            amount * kumosql_eval::Numeric::ONE
        );
    }
}

use arrow_array::{ArrayRef, Decimal128Array, Int32Array, RecordBatch, TimestampMicrosecondArray};
use kumosql_arrow::{evaluate, from_result, from_table, to_table, Error};
use kumosql_eval::{Database, EvalOptions, EvalType as T, Numeric, Table, Value as V};
use std::sync::Arc;

fn sample() -> Table {
    Table::new(
        vec![
            ("id".into(), T::Int64),
            ("flag".into(), T::Bool),
            ("label".into(), T::String),
            ("amount".into(), T::Numeric),
            ("ts".into(), T::Timestamp),
        ],
        vec![
            vec![
                V::Int64(i64::MIN),
                V::Bool(false),
                V::str("雪😀"),
                V::numeric("0.000000001"),
                V::Timestamp(-1),
            ],
            vec![V::Null; 5],
            vec![
                V::Int64(i64::MAX),
                V::Bool(true),
                V::str(""),
                V::Numeric(Numeric::from_scaled(Numeric::LIMIT - 1).unwrap()),
                V::Timestamp(0),
            ],
        ],
    )
}

#[test]
fn exact_round_trip_including_offsets_and_empty_batches() {
    let t = sample();
    let b = from_table(&t).unwrap();
    assert_eq!(to_table(&b).unwrap(), t);
    assert_eq!(to_table(&b.slice(1, 2)).unwrap().rows, t.rows[1..]);
    let empty = to_table(&b.slice(0, 0)).unwrap();
    assert!(empty.rows.is_empty());
    assert_eq!(empty.columns, t.columns);
    assert_eq!(from_table(&empty).unwrap().schema(), b.schema());
}

#[test]
fn native_and_arrow_results_agree() {
    let t = sample();
    let b = from_table(&t).unwrap();
    let sql = "SELECT id, flag, label, amount, ts FROM items WHERE flag IS NOT NULL ORDER BY id";
    let opts = EvalOptions::default();
    let db = Database::with_tables([("items", t)]);
    let result = kumosql_eval::evaluate(sql, &db, &opts).unwrap();
    let out = evaluate("items", &b, sql, &opts).unwrap();
    assert_eq!(out, from_result(&result).unwrap());
    assert_eq!(to_table(&out).unwrap().rows, result.rows);
    assert_eq!(out.num_rows(), 2);
}

fn batch(a: impl arrow_array::Array + 'static) -> RecordBatch {
    RecordBatch::try_from_iter([("x", Arc::new(a) as ArrayRef)]).unwrap()
}

#[test]
fn reject_loss_and_bad_values() {
    let decimal = |n, s| {
        Decimal128Array::from(vec![n])
            .with_precision_and_scale(38, s)
            .unwrap()
    };
    assert_eq!(
        to_table(&batch(decimal(1, 10))),
        Err(Error::UnsupportedType)
    );
    assert_eq!(
        to_table(&batch(decimal(Numeric::LIMIT, 9))),
        Err(Error::InvalidValue)
    );
    assert_eq!(
        to_table(&batch(Int32Array::from(Vec::<i32>::new()))),
        Err(Error::UnsupportedType)
    );
    assert_eq!(
        to_table(&batch(TimestampMicrosecondArray::from(vec![0]))),
        Err(Error::UnsupportedType)
    );
    assert_eq!(
        to_table(&batch(
            TimestampMicrosecondArray::from(vec![i64::MAX]).with_timezone("UTC")
        )),
        Err(Error::InvalidValue)
    );
    let mut t = sample();
    t.rows[0][0] = V::str("private_marker");
    assert_eq!(from_table(&t).unwrap_err(), Error::InvalidValue);
    t.rows[0].pop();
    assert_eq!(from_table(&t).unwrap_err(), Error::InvalidShape);
}

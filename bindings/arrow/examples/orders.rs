use arrow_array::{ArrayRef, Int64Array, RecordBatch};
use kumosql_eval::EvalOptions;
use std::sync::Arc;

fn main() {
    let amounts = Int64Array::from(vec![Some(5), None, Some(7)]);
    let batch = RecordBatch::try_from_iter([("amount", Arc::new(amounts) as ArrayRef)]).unwrap();
    let out = kumosql_arrow::evaluate(
        "orders",
        &batch,
        "SELECT SUM(amount) AS total FROM orders",
        &EvalOptions::default(),
    )
    .unwrap();
    let total = out.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
    assert_eq!(total.value(0), 12);
}

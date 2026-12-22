# GoogleSQL evaluation and types

`kumosql eval` runs a query on rows you give it. The same evaluator is a Rust library:

```rust
use kumosql::eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};

let mut db = Database::new();
db.add(
    "orders",
    Table::new(
        vec![("status".into(), EvalType::String)],
        vec![vec![Value::String("open".into())]],
    ),
);
let result = evaluate(
    "SELECT status, COUNT(*) AS n FROM orders GROUP BY status",
    &db,
    &EvalOptions::default(),
).expect("the query evaluates");
assert_eq!(result.rows, vec![vec![Value::String("open".into()), Value::Int64(1)]]);
```

Use `kumosql::sql::parse_query` for the parsed tree and `kumosql::types` for static type inference, function signatures, and schema checks. The evaluator works with supplied Rust values and returns an error for unsupported SQL.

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

## From the command line

```sh
kumosql eval "SELECT status, COUNT(*) AS n FROM orders GROUP BY status" --table orders=orders.csv
kumosql eval "SELECT * FROM above(2)" --tables rows.json --table-function above.sql
```

- `--table NAME=FILE` (repeatable) reads the rows of one table from a `.csv`, `.tsv`, `.json` or `.jsonl` file. Each column gets the type that all its values fit.
- `--tables FILE` and `--tables-json JSON` give several tables and the query parameters in one JSON object. `kumosql sample-data` prints such an object.
- `--table-function FILE` (repeatable) reads `CREATE TABLE FUNCTION` statements that the query calls.
- `--time-zone` and `--now-micros` set the session time zone and the clock.

When a query cannot be evaluated, the error says why, for example `a division by zero` or `function ST_GEOGPOINT`. It never quotes a value, a column or a table name.

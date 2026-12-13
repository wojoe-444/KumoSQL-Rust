# Apache Arrow exchange

This optional Rust workspace uses Arrow 60.2 and the local evaluator. Add
`kumosql-arrow = { path = "/path/to/KumoSQL-Rust/bindings/arrow" }`
and `arrow-array = "60.2"` to an application. The default KumoSQL build
has no Arrow dependency. This adapter is available from source.

Run the [orders example](examples/orders.rs) and tests from the repository root.

```sh
cargo run --locked --manifest-path bindings/arrow/Cargo.toml --example orders
cargo test --locked --manifest-path bindings/arrow/Cargo.toml
```

Use `evaluate` to explicitly run a local query on a named batch.
For a multi-table database use `to_table` for each batch, then
`from_result` on the evaluator output. Use `from_table` for direct exchange.
Caller-owned buffers remain valid. Each conversion copies values into new
storage, including strings, with no per-row JSON, disk or network activity.
Allow memory for both representations.

| Arrow type | GoogleSQL |
| --- | --- |
| Int64 | INT64 |
| Boolean | BOOL |
| Utf8 | STRING |
| Decimal128(38, 9) | NUMERIC |
| Timestamp(Microsecond, UTC) | TIMESTAMP |

Named columns, null cells and empty batches with columns are supported.
Output fields are nullable. Field and schema metadata are discarded.
Other types, units, time zones, decimal scales and precisions are rejected.
Out-of-range timestamps and decimals fail without rounding. Errors omit
SQL, field names and cell values.

# GoogleSQL evaluation and types

Use `kumosql eval` to evaluate a query against local data with the Rust evaluator. The table loader takes CSV, TSV, JSON, or JSONL. Associate a file with the table name used in SQL.

```sh
kumosql eval "SELECT status, COUNT(*) AS n FROM orders GROUP BY status" --table orders=orders.csv --json
```

Omit `--table` for a query over literals. The evaluator returns an error for invalid SQL or a runtime error and an unsupported verdict for SQL outside its implementation. Its results provide evidence for the supplied data. The [query runner](query-runner.md) also offers DuckDB and BigQuery when you need those engines.

In Rust, [`kumosql-sql`](../crates/kumosql-sql/src/lib.rs) provides the GoogleSQL parser, AST, SQLX reader, and script support. [`kumosql-types`](../crates/kumosql-types/src/lib.rs) infers result types from a schema and supplies BigQuery checks. [`kumosql-eval`](../crates/kumosql-eval/src/lib.rs) evaluates parsed queries and statements over in-memory tables. At the CLI, `q run --schema-snapshot FILE` incorporates known column types into preflight checks. The MCP tool `check_query` returns static findings and output types where they can be inferred.

For background on covered BigQuery semantics, see the [upstream evaluator](upstream/docs/gsql-eval.md) and [type-inference notes](upstream/docs/type-inference.md).

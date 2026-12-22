### New

- **`kumosql types` lists the output columns of a query with their types** and the type errors that BigQuery would raise. `--functions` adds your own functions, and `--qualify` puts a table alias on every column. See [checking a query against a schema](docs/cli.md#checking-a-query-against-a-schema).
- **`kumosql check` takes a schema.** With `--schema` it also finds type errors, `NOT IN` over columns that can be NULL, and filters that cannot skip partitions. `--fail-on findings` and `--fail-on ties` set exit status 3.
- **`kumosql snapshot-check` describes a column export** before you use it as a schema. `--max-age-days` fails when it is too old.

### Changed

- `kumosql check` uses the `schema` key of `kumosql.yaml`, as `rewrite` does.
- `kumosql check` names a reserved word used as an alias. Before, it only said that the query does not parse.

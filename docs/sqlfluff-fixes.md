# Fix SQLFluff diagnostics in SQL and SQLX

Pass one GoogleSQL query or Dataform model and the codes you want to fix. Omitting the codes selects all eight. Codes are case-insensitive. KumoSQL edits all supported occurrences in a fixed order, then returns `sql`, `changed` and the distinct `applied` codes in execution order. An unresolved fix leaves the text alone. An unknown code is an input error.

```python
import kumosql

sql = '''config { type: "view" }
SELECT amount FROM ${ref("orders")} o JOIN customers c ON c.id = o.customer_id'''
result = kumosql.fix_sql(
    sql, ["RF02", "AM05", "ST09"],
    schema={
        "orders": {"fields": [{"name": "customer_id", "type": "INT64"},
                              {"name": "amount", "type": "NUMERIC"}]},
        "customers": {"fields": [{"name": "id", "type": "INT64"}]},
    },
)
print(result["sql"])
# config { type: "view" }
# SELECT o.amount FROM ${ref("orders")} o INNER JOIN customers c ON o.customer_id = c.id
```

Supply complete fields in physical column order. Python also accepts a schema path or `schema_text` with JSON or DDL. Pass guaranteed unique keys separately, for example `unique_keys={"customers": [["id"]]}`. A composite key uses one inner list with multiple names. These are caller assertions.

| Code | Edit |
| --- | --- |
| AM04 | Expand projection stars in column order using known table, CTE or derived columns. |
| AM06 | Match mixed GROUP BY and ORDER BY references to the first style where positions and names can be mapped. |
| RF02 | Qualify bare columns with a single known owner in multi-source queries. |
| ST11 | Remove an unused LEFT JOIN when a supplied or inferred key rules out additional rows. |
| ST03 | Remove unused top-level CTEs, including chains. |
| ST05 | Lift eligible FROM and JOIN subqueries into named CTEs using the existing checked lifter. |
| ST09 | Put the earlier relation first in qualified ON comparisons and reverse inequalities as needed. |
| AM05 | Make a bare JOIN explicit as INNER JOIN. |

SQLX config and operation blocks stay intact. Literal ref and resolve calls retain their spelling when their relation survives. A computed interpolation can affect bindings, so the fixer leaves that query alone. No JavaScript or SQL runs. The CLI reads only the input and any requested schema file. No source files are written. Review the returned edits before applying them. For proof-gated optimization use `rewrite`.

## Other callers

```sh
kumosql fix 'SELECT * FROM orders' --rule AM04 --schema schema.json
kumosql fix 'SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id' \
  --rule ST11 --schema schema.json --unique-keys '{"customers":[["id"]]}'
```

```rust
use kumosql::{fix_sql, types::TypeCatalog, UniqueKeys};

let mut tables = TypeCatalog::new();
tables.add_table("orders", vec![("id".into(), None), ("amount".into(), None)]);
let result = fix_sql("SELECT * FROM orders", &["AM04"], &tables, &UniqueKeys::new()).unwrap();
assert_eq!(result.sql, "SELECT id, amount FROM orders");
```

The Rust facade exposes `fix_sql` with the default or `rewrite` feature. A parsed `Kumo` query also offers `query.fix(&["AM04"], &keys)` using its schema. The implementation lives in `kumosql_rewrite::fix_sql`. JSON clients can use `kumosql_api::fix_sql` or native protocol operation `fix` with `sql`, optional `rules`, `schema_text` and `unique_keys`. MCP offers `fix_query` with project schemas, optional rule codes and a JSON string for unique keys.

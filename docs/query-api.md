# Analyzing one query from Rust

`kumosql::Kumo` is the short path through KumoSQL's analysis engines when an application holds
one SQL or Dataform SQLX query as a string. It covers tables, columns, lineage, static checks,
formatting, inferred types and verified optimization. The existing modules (`kumosql::pipeline`,
`kumosql::types`, `kumosql::rewrite`, ...) stay available for anything more specific.

```toml
[dependencies]
kumosql = "0.3"
```

```rust
use kumosql::{Kumo, QueryError};

fn main() -> Result<(), QueryError> {
    let kumo = Kumo::new();
    let query = kumo.query("SELECT id, amount * 2 AS doubled FROM shop.orders WHERE amount > 0")?;

    query.tables();        // ["shop.orders"]
    query.column_names();  // ["id", "doubled"]
    query.lineage();       // sources per column, filter columns, gaps
    query.checks();        // static findings, gaps and tie analysis
    query.types();         // output column types, findings and named unknowns
    query.format()?;       // formatted SQL, SQLX blocks kept verbatim
    query.optimize();      // verified rewrites, applied only when admitted

    let report = kumo.analyze("SELECT a FROM d.t")?; // every analysis at once
    Ok(())
}
```

A runnable version lives in [`examples/kumo-query`](../examples/kumo-query/src/main.rs), an
independent Cargo project:

```sh
cargo run --manifest-path examples/kumo-query/Cargo.toml
```

## Reuse and caching

`Kumo::query` parses and traces the text once. Each other analysis is computed on first use and
cached in the `Query`, so calling `checks()`, `types()`, `format()` or `optimize()` again
returns the same value without repeating the work. `Query::report()` reuses whatever is already
cached.

Caches belong to one `Query`. Another call to `Kumo::query`, even with the same text, starts
empty, so it can never return another query's results. A `Query` keeps the schema context it was
created with. `Kumo::with_schema` returns a new `Kumo` and does not affect existing queries.
`Kumo` and `Query` are `Send + Sync`.

## Schema context

Without a schema, `SELECT *` over an unknown table is a reported gap
(`lineage().opaque`, `lineage().star_tables`), and column types stay unknown unless the query
fixes them. Supply your tables to expand stars, type columns and check column names:

```rust
let kumo = kumosql::Kumo::new().with_schema_text(r#"{
  "shop.orders": [
    {"name": "id", "type": "INT64", "mode": "REQUIRED"},
    {"name": "amount", "type": "NUMERIC"},
    {"name": "customer", "type": "RECORD", "fields": [{"name": "name", "type": "STRING"}]}
  ]
}"#)?;
let query = kumo.query("SELECT * FROM shop.orders")?;
// columns: id INT64, amount NUMERIC, customer STRUCT<name STRING>
```

`with_schema_text` accepts the same text as `SchemaFile::parse`: a nested JSON or YAML object of tables
(or BigQuery table resources and the other layouts `kumosql_pipeline::schema_file` documents),
`CREATE TABLE` DDL, or an `INFORMATION_SCHEMA.COLUMNS` snapshot. Use `with_schema` to pass a
`kumosql::pipeline::SchemaFile` you built yourself. REPEATED fields become arrays and RECORD
fields structs. The schema is only read. KumoSQL never fetches one.

## Dataform SQLX

SQLX is analyzed without running JavaScript. Literal `ref()` and `resolve()` calls name tables
(resolved against the schema context when it lists them). Every other interpolation stays
visible as an unknown instead of being guessed:

- `interpolations()` lists each `${...}` with whether it is a literal relation reference, and
  `unresolved_sqlx()` lists the computed ones.
- Lineage, checks and types treat a computed interpolation as an opaque name, so it shows up in
  `lineage().tables` (with `resolved: false`), `unresolved` columns or type `unknowns`.
- `format()` returns `QueryError::UnsupportedSqlx` for a computed interpolation. The query's
  other analyses remain available.

## Verified optimization

`optimize()` applies the registered rewrite rules in canonical order (layout formatting is left
to `format()`). The equivalence prover checks every step and the end-to-end change.
`Optimization::sql` is the rewritten query only when `admission.permitted` is true. Otherwise it
is the input unchanged. A conditional, scoped or unproven rewrite is reported through `status`,
`admission.reasons`, `verification` and `steps`, but never applied. For example, dropping
`WHERE 1 = 1` from `SELECT a / b AS r FROM t WHERE 1 = 1` holds only where `a / b` does not
fail, so it is refused with `out_of_scope`.

To authorize declared facts or a narrower scope, use `kumosql::rewrite` directly with an explicit
`AdmissionPolicy`.

## Errors and privacy

`QueryError` is a small enum (`InvalidQuery`, `InvalidSchema`, `TimedOut`, `UnsupportedSqlx`).
Its messages never include the query or schema text, so they can be logged. Empty input, more
than one statement and unparseable text are all `InvalidQuery`.

Everything runs in the calling process. `Kumo` reads no files, opens no connections and keeps
no state outside the values you hold. The per-query lineage time limit is read from
`KUMOSQL_LINEAGE_MODEL_SECONDS`, as for `Pipeline`.

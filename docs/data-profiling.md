# Data profiling and reconciliation

In brief: KumoSQL can summarize values in a local file, check whether a set of columns makes a reliable key, and compare rows between versions of a table.

From the command line, `kumosql data-profile`, `key-check` and `reconcile` run these on local files; see [checks on local rows](cli.md#checks-on-local-rows). `profile-sql` and `key-check-sql` write the same queries for a warehouse table. The rest of this page is about the library.

Use `LocalExecutor::load_text` to profile a UTF-8 string in memory. The executor infers types from the rows and runs the profile locally. Saving a result requires a separate call to `data_profile::save_profile`.

```rust
use kumosql::analysis::data_profile::{self, Format, LocalExecutor, ProfileOptions};

let mut executor = LocalExecutor::new();
executor.load_text("items", "id,qty\n1,2\n2,3\n", Format::Csv)?;
let profile = data_profile::profile_table("items", &mut executor, &ProfileOptions::default())?;
assert_eq!(profile.row_count, 2);
```

`Format::Csv` and `Format::Tsv` read a header row and treat empty fields as NULL. `Format::Json` reads an array of objects. `Format::JsonLines` reads one object per nonblank line. Missing fields count as NULL. For files, `load_file` uses the same parsers and accepts either JSON layout for `.json`, `.jsonl` and `.ndjson`. Both loaders read the whole input into memory.

Use `analysis::key_check::key_check` to check uniqueness, NULLs, and join fan-out. Use `analysis::reconcile::reconcile` to match inputs on keys and compare values using the rules, tolerances, and crosswalks you provide.

Use `analysis::duckdb_executor::DuckDbExecutor` for a local DuckDB database or configure the BigQuery executor explicitly. The executor you supply determines where queries run.

Use `analysis::value_containment::check_containment_file` with a saved profile file or folder and two `table.column` selectors to learn whether every value of one column appears in another. The answer is `contained` or `not_contained` only when the recorded value sets prove it, and `unknown` otherwise. `profile_table` records a column's complete value set when its most common values turn out to be all of them, so raise `top_values` for small key columns.

## Local Dataform queries

`kumosql::duckdb::translate_sql` translates a single read-only GoogleSQL query or a SQLX query body. Leading `config` and `js` blocks can stay in the input. KumoSQL never runs JavaScript, materializes the model or decides which incremental branch applies. Supply compiled SQL for conditional expressions such as `${when(...)}`, operations or test inputs.

Give `SqlxBindings` an explicit local `schema.table` or `catalog.schema.table` for each literal `ref` or `resolve` target and for `self()`. Calls must occupy whole table positions. Pass the same bindings to `DuckDbExecutor::with_sqlx_bindings` for local execution and column lookup. A missing binding is an error even when a local table has the same name.

```rust
use kumosql::{duckdb::SqlxBindings, sql::sqlx::RefTarget};

let mut bindings = SqlxBindings::default();
bindings.relations.insert(
    RefTarget { name: "orders".into(), ..Default::default() },
    "main.sample_orders".into(),
);
let sql = bindings.translate("config { type: 'view' }\nSELECT id FROM ${ref('orders')}")?;
assert_eq!(sql, "SELECT \"id\" FROM \"main\".\"sample_orders\"");
```

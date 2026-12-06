# Data profiling and reconciliation

Use `kumosql::analysis::data_profile::LocalExecutor::load_file` to load CSV, TSV, JSON, or JSONL data. Pass the executor and `ProfileOptions` to `data_profile::profile_table` for column statistics. If you want to save the result, call `data_profile::save_profile` with a local directory.

Use `analysis::key_check::key_check` to check uniqueness, NULLs, and join fan-out. Use `analysis::reconcile::reconcile` to match inputs on keys and compare values using the rules, tolerances, and crosswalks you provide.

Use `analysis::duckdb_executor::DuckDbExecutor` for a local DuckDB database or configure the BigQuery executor explicitly. The executor you supply determines where queries run.

Use `analysis::value_containment::check_containment_file` with a saved profile file or folder and two `table.column` selectors to learn whether every value of one column appears in another. The answer is `contained` or `not_contained` only when the recorded value sets prove it, and `unknown` otherwise. `profile_table` records a column's complete value set when its most common values turn out to be all of them, so raise `top_values` for small key columns.

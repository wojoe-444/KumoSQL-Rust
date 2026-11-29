# Data profiling and reconciliation

Use `kumosql::analysis::data_profile::LocalExecutor::load_file` to load CSV, TSV, JSON, or JSONL data. Pass the executor and `ProfileOptions` to `data_profile::profile_table` for column statistics. If you want to save the result, call `data_profile::save_profile` with a local directory.

Use `analysis::key_check::key_check` to check uniqueness, NULLs, and join fan-out. Use `analysis::reconcile::reconcile` to match inputs on keys and compare values using the rules, tolerances, and crosswalks you provide.

Use `analysis::duckdb_executor::DuckDbExecutor` for a local DuckDB database or configure the BigQuery executor explicitly. The executor you supply determines where queries run.

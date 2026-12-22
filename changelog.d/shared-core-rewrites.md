### Fixed

- **`shared-core` writes the base, rewrites and checks for more models.** Consumers that use `SELECT DISTINCT`, roll up an already grouped or ranked subquery, keep rows with `QUALIFY`, or join a filtered, ranked or deduplicated lookup now get a `rewrite_sql` and a `check_sql`: their own query stays, and only the tables the base covers are read from it. The base gains the columns they read.
- **`shared-core` gives an existing `UNION` base its missing columns.** A base that cannot be rebuilt keeps its own query, with the columns `LEFT JOIN`ed on a key it already holds, and its consumers get rewrites and checks over it. That it holds each row of the key's table once is stated as an assumption.

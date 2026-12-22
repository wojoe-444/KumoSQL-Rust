### Fixed

- **`shared-core` rewrites models with a `LIMIT` or a subquery inside an expression.** `IN (SELECT ...)`, `EXISTS (...)` and scalar subqueries stay in the consumer's own query, with their reads of the shared tables pointed at the base, and get a `rewrite_sql` and a `check_sql` like the rest. A note says that a `LIMIT` whose `ORDER BY` has ties can make the check compare different rows.

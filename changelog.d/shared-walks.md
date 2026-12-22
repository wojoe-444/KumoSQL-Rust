### Changed

- **`kumosql_sql::expr_walk::PartMut` is public.** A mutable walk with its own rule per kind of node
  is written over it: `visit_parts` knows the children of every node.

### Fixed

- **`semantic-parity` reads every kind of expression.** An aggregate inside `STRUCT`, an array or a
  subscript now makes a query aggregated, and names inside `LIKE ANY`, `STRUCT`, arrays and window
  clauses are compared without their case and table alias.

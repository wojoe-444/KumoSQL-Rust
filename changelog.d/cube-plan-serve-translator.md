### Changed

- **`cube-plan` reads more Malloy, through the `kumosql serve` translator.** Measures such as `sum(amount * qty)`, filters with `or`, `coalesce` and `nullif` are now rolled up as aggregates of an expression (`measures[].expr` in a cube spec). What a cube cannot hold but `serve` compiles (literal join conditions, aggregates over joined columns, joins that fan out) is covered by a query over the base tables, listed in `semantic.measures[].base_table` and counted apart in `measures_from_base_table`. What neither reads stays uncovered with both reasons and a next step.

### Fixed

- **An empty Malloy sum is 0 in `cube-plan` SQL**, as in `kumosql serve`, instead of NULL. Hand-written cube specs are unchanged.
- **A string literal in a Malloy join condition is no longer read as a column name.** `on ... and regions.kind = 'store'` could plan a join of a column `store`; it is now read from the base tables.

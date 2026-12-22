### New

- **Map a SQL report onto a Malloy model (library).** `kumosql_analysis::report_map::map_report` takes a report model and a Malloy model and returns, for every column (per `UNION` branch), the matching measure or dimension ranked with evidence, a `proven`, `likely` or `no_measure_yet` label with the differences and a check that settles them, suggested Malloy for what the model lacks, and a draft `.malloy` query that keeps the report's filters and grain. Names alone never make a column proven.

### Fixed

- **Malloy measures read as Malloy computes them.** In the measure lowering behind `metric_consistency_with_malloy`, `count(x)` and `x.count()` are distinct counts; a `{ where: ... }` on a measure reference adds to the measure's own filter instead of replacing it, and applies to both sides of a ratio; `!=` and `not` in filters keep NULL rows; renamed columns and computed dimensions are expanded; and filters on tables with hyphenated project names are read.

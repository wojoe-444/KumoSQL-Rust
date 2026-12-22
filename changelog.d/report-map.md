### New

- **`report-map` answers for the whole report.** Besides the per-column mapping (also `kumosql_api::report_map` and the library `kumosql_analysis::report_map`), it compiles the draft `.malloy` file and compares it with the report as `serve` does, writes one read-only query that compares their rows, and lists next steps; `kumosql.yaml`'s `schema` now applies to it. It is also the MCP tool `report_map` and Python `report_map`. A field whose name matches but which sums another column is named in the check instead of offered. Nothing is run or written. See [report-map](docs/report-map.md).

### Fixed

- **Malloy measures read as Malloy computes them.** In the measure lowering behind `metric_consistency_with_malloy`, `count(x)` and `x.count()` are distinct counts; a `{ where: ... }` on a measure reference adds to the measure's own filter instead of replacing it, and applies to both sides of a ratio; `!=` and `not` in filters keep NULL rows; renamed columns and computed dimensions are expanded; and filters on tables with hyphenated project names are read.

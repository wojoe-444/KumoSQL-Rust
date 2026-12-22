### Fixed

- **One catalog of aggregate functions.** `cube-plan` no longer takes `COUNTIF` and other aggregates
  for grouping columns under `GROUP BY ALL`, `rows_filtered` refuses a predicate with any aggregate,
  and functions such as `ST_UNION_AGG` or `JSON_AGG` count as aggregates in pipeline analysis.

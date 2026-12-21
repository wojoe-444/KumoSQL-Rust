### Fixed

- **Metric definitions keep the filters of a `SELECT *`.** When a column was read through a `SELECT *` that no other `SELECT` above it named, its `WHERE`, `QUALIFY`, join conditions, joins that can repeat rows and `LIMIT` were left out of the definition, so two metrics with different row filters could compare equal. They are now reported as for a `SELECT` that names its columns, including in `union_branch_metric_definitions`.

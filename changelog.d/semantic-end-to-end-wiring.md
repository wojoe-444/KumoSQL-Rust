### New
- Lower parsed Malloy semantic measures (`sum`, `count`, `count_distinct`, `avg`, `min`, `max`, ratios, scale factors, and `where:` filters) into `MetricDefinition`s and expose `metric_consistency_with_malloy` in `kumosql-analysis`.
- Add `kumosql_analysis::semantic_contracts` connecting `kumosql/fd-contract/v1` `pick` contracts to static tie-determinism verification, `entity` contracts to `ProverSchema` / `TableFactsSpec`, and `kumosql/stand-in/v1` contracts to downstream consumer compliance checks (`compliant`, `non_compliant`, `unknown`).
- Add `kumosql_analysis::semantic_coverage` for offline layer-by-layer coverage across SQLX models, Malloy sources/measures, output specs, semantic catalogs, and BI dashboards with optional separate profile JSON measurements.
- Add optional `semantic:` section (`models`, `output_specs`, `contracts`, `catalog`, `ignore`) to `kumosql.yaml` and `schemas/v1/config.schema.json`, merging `semantic.ignore` with `malloy_ignore`.
- Add bounded, closed-world offline MCP tools `check_fd_contracts`, `check_stand_ins`, and `semantic_coverage` in `kumosql-mcp` and expose them via `kumosql mcp tools` / `kumosql mcp call`.

### Fixed

- **Offline MCP CLI cursor pagination and citations.** `kumosql mcp call` now routes tool execution through `kumosql_mcp::registry::run_bounded`, so pagination cursors round-trip across pages with the tool's salt, `references` are populated for target tables, and `hard_cap` plus panic isolation apply consistently without writing `ui.log`.
- **Safe structural MCP CLI errors.** `kumosql mcp call` now reports actionable structural error messages (unknown/missing arguments, cursor conflicts or mismatches, ambiguous or missing tables, invalid predicates) without echoing caller SQL, private identifiers, or file contents.
- **UTF-8 BOM arguments files.** `kumosql mcp call --arguments` now strips an optional leading UTF-8 BOM before parsing JSON.
- **Offline MCP hints and schema alignment.** Fixed `find_existing` to suggest `find_tables need=...` instead of `query=...`, aligned `describe_table` to cite `--schema` and omit open-world `profile_table` hints in closed-world mode, omitted BigQuery lookup flags from `trace_column` opaque-view hints in closed-world mode, and allowed `rows_filtered` to summarize upstream filters for a table when both `column` and `predicate` are omitted.

### Changed

- **Expanded offline MCP CLI toolset.** Exposed pure in-memory closed-world tools in `kumosql mcp tools` / `kumosql mcp call`: `compare_queries`, `clean_query`, `rewrite_query`, `fix_query`, `format_query`, `convert_to_sqlx`, `project_checks`, `deployed_status`, `check_malloy` (inline `text` only), and `metric_consistency`.
- **Lazy per-table `describe_table` computation.** Added per-model profiling, role inference, unused-column, and targeted definition-conflict helpers so describing one table avoids unnecessary full-project computation.

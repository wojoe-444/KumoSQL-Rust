### New

- **`kumosql mcp serve` runs the MCP server.** The stdio server was library-only. It loads a Dataform project once, reloads it after an edit and answers an agent's questions with no network access. It honours `kumosql.yaml`, takes a compiled graph, and saves its index only with `--cache` or `--cache-dir`. See [the MCP server](docs/mcp-server.md).
- **`kumosql equivalence list|add|remove|suggest` manages the saved crosswalk.** `suggest` proposes entries between two sets of tables from what their columns mean, with the command that would save each one.
- **Nine more tools in `kumosql mcp tools` and `mcp call`:** `check_query`, `profile_table`, `join_profile`, `writers`, `readers`, `freshness`, `owner`, `where_defined` and `reconcile_summary`. They answer offline, from the project and inline data.

### Changed

- **MCP sessions take the same project inputs as the command line.** `mcp::Options` has `compiled_graph`, `ignore`, `generated_marker` and `generated_header_lines`, and `source_schema` also reads DDL, YAML and `INFORMATION_SCHEMA.COLUMNS` exports.

### Fixed

- **A damaged crosswalk file is never overwritten.** `equivalences::add`, `remove` and `remove_entry` read a file with one bad entry as empty and then saved over it. They now refuse, and `equivalences::check_files` says which entry is wrong.
- **Deeply nested SQL no longer stops the MCP server.** The project index is built on a thread with a large stack.

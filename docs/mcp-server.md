# MCP server

Register the Rust `kumosql` binary with an MCP client to let an agent ask questions about a project without reading the whole pipeline report.

```json
{
  "mcpServers": {
    "kumosql": {
      "command": "kumosql",
      "args": ["mcp", "/absolute/path/to/project", "--offline"]
    }
  }
}
```

If the client cannot find the executable, set `command` to its absolute path. The server uses newline-delimited JSON-RPC over stdio and writes diagnostics to stderr.

| Question | Tools |
| --- | --- |
| Which tables are available and what does one contain? | `list_tables`, `find_tables`, `describe_table` |
| What produces this column and what would a change affect? | `trace_column`, `impact`, `find_existing` |
| Is a query valid, or do two queries agree? | `check_query`, `compare_queries`, `clean_query` |
| What writes or reads this asset? | `writers`, `readers`, `freshness`, `owner`, `where_defined`, `references` |
| Is a join key supported by the data? | `profile_table`, `join_profile` |
| What differences are already known? | `crosswalk_lookup`, `rules_list`, `reconcile_summary` |

Supply the same project inputs as for [pipeline analysis](pipeline-analysis.md), including `--source-schema`, `--job-sql`, and `--boundary`, to extend what the server can trace. Pass `--asset-index FILE` for asset questions or `--profiles DIR` for saved profiles. `kumosql profile-mcp --profiles DIR` serves just the saved profile resources.

Review the answer's coverage and assumptions before acting. The server has bounded responses and describes sources it could not see. See the [server command reference](../README.md#servers) for the full tool list, cold analysis, and runtime options.

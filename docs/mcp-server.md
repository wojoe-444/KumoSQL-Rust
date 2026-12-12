# Embed the MCP protocol

Enable the optional `mcp` Cargo feature.

```sh
cargo add kumosql@0.3 --features mcp
```

Use `kumosql::mcp::Session` to configure a local project and call `Session::start` to build its index. Construct a `Server` with the session and call `serve` with your own input and output streams. The protocol library handles JSON-RPC framing, bounded analysis answers, and optional local profile resources. You choose where those streams go.

Set `Options::no_cache` to disable the saved index, or provide a local cache directory outside the analyzed project. A session uses BigQuery only when the caller supplies a warehouse configuration and the tool request explicitly calls for it.

## Profile inline data

`profile_table` accepts a small sample even in a session with default settings and no project, snapshot or credentials. For example, pass these `tools/call` parameters to `Server::dispatch`.

```json
{"name":"profile_table","arguments":{"table":"items","format":"csv","data":"id,qty\n1,2\n2,3\n"}}
```

`table` labels the result. Supply both `data` (up to 16,384 UTF-8 bytes) and `format` (`csv`, `tsv`, `json` for an array of objects, or `jsonl`/`ndjson` for one object per nonblank line). Omit `file`, `duckdb`, `project`, `run` and `save`. The server processes the sample in memory without loading a project, contacting a warehouse or saving a profile.

The sample travels over the MCP streams you configure. The answer includes column names, statistics and quoted, clipped common values. Set `show_values` to `false` to omit common values and text extrema. Numeric and temporal ranges remain visible.

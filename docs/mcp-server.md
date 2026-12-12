# Embed the MCP protocol

Enable the optional `mcp` Cargo feature.

```sh
cargo add kumosql@0.3 --features mcp
```

## Start with inline SQL or SQLX

The default session needs no project folder, schema snapshot, repository or index. Send a JSON-RPC request directly or call `serve` with your own streams.

```rust
use kumosql::mcp::{Server, Session};

let server = Server::new(Session::new(Default::default(), Default::default()));
let reply = server.handle_line(
    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"check_query","arguments":{"sql":"SELECT 1 AS n"}}}"#,
).unwrap();
```

| Tool | Example arguments |
| --- | --- |
| `check_query` | `{"sql":"config { type: 'view' }\nSELECT id FROM ${ref('orders')}"}` |
| `compare_queries` | `{"left":"SELECT id FROM orders WHERE TRUE","right":"SELECT id FROM orders"}` |
| `clean_query` | `{"sql":"SELECT id FROM orders WHERE 1 = 1"}` |
| `rewrite_query` | `{"sql":"SELECT id FROM orders WHERE 1 = 1","rules":["remove_trivial_predicates"]}` |
| `format_query` | `{"sql":"select id,x from orders where id>1"}` |

Checks and comparisons cover the query body only. SQLX blocks, including pre- and post-operations, are excluded. Without a project, literal `ref` and `resolve` calls use the supplied table or dataset and table names. Set `self_table` for `${self()}`. Unknown columns and keys limit the available checks. No JavaScript runs. Supply compiled SQL for dynamic expressions.

For `compare_queries`, `same_tie_breaking` defaults to `false`. Setting it to `true` assumes both queries break ordering ties the same way. The answer lists this under `assumptions`. It does not establish a unique ordering.

Cleanup and rewriting offer changes only after verification. Omit `rules` to use the cleanup defaults. Formatting checks the layout on SQL with literal references masked, then restores those references. These tools preserve SQLX blocks and never write files. Short results appear in `cleaned_sql`, `rewritten_sql` or `formatted_sql`. Use `offset` to page through a longer diff and `max_bytes` to increase the response limit.

## Add a project

Configure a local project in `kumosql::mcp::Session` and call `Session::start` to build its index. Project tools such as `list_tables` and `clean_query` with `table` require this context. Draft checks and comparisons then resolve references against the loaded project.

Set `Options::no_cache` to disable the saved index, or provide a local cache directory outside the analyzed project. A session uses BigQuery only when the caller supplies a warehouse configuration and the tool request explicitly calls for it.

## Profile inline data

`profile_table` accepts a small sample even in a session with default settings and no project, snapshot or credentials. For example, pass these `tools/call` parameters to `Server::dispatch`.

```json
{"name":"profile_table","arguments":{"table":"items","format":"csv","data":"id,qty\n1,2\n2,3\n"}}
```

`table` labels the result. Supply both `data` (up to 16,384 UTF-8 bytes) and `format` (`csv`, `tsv`, `json` for an array of objects, or `jsonl`/`ndjson` for one object per nonblank line). Omit `file`, `duckdb`, `project`, `run` and `save`. The server processes the sample in memory without loading a project, contacting a warehouse or saving a profile.

The sample travels over the MCP streams you configure. The answer includes column names, statistics and quoted, clipped common values. Set `show_values` to `false` to omit common values and text extrema. Numeric and temporal ranges remain visible.

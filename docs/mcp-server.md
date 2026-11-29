# Embed the MCP protocol

Enable the optional `mcp` Cargo feature.

```sh
cargo add kumosql@0.2 --features mcp
```

Use `kumosql::mcp::Session` to configure a local project and call `Session::start` to build its index. Construct a `Server` with the session and call `serve` with your own input and output streams. The protocol library handles JSON-RPC framing, bounded analysis answers, and optional local profile resources. You choose where those streams go.

Set `Options::no_cache` to disable the saved index, or provide a local cache directory outside the analyzed project. A session uses BigQuery only when the caller supplies a warehouse configuration and the tool request explicitly calls for it.

# Local SQL and SQLX language server

The language server is an optional feature of the CLI and is not in the default
install. With Rust 1.90 or newer, install it from crates.io with
`cargo install kumosql-cli --version '=0.3.6' --locked --features lsp`, or build
it from a checkout as below. The smoke test uses Python 3.10+
and the actual executable. On Windows append `.exe` to the executable path.

```sh
cargo build --locked -p kumosql-cli --features lsp
python scripts/test-lsp.py target/debug/kumosql
cargo install --locked --path crates/kumosql-cli --features lsp
```

In Neovim 0.11+, after installing the binary on PATH, add the following to init.lua.

```lua
vim.filetype.add({ extension = { sqlx = "sqlx" } })
vim.lsp.config("kumosql", {
  cmd = { "kumosql", "lsp" },
  filetypes = { "sql", "sqlx" },
  root_markers = { "workflow_settings.yaml", "dataform.json", ".git" },
})
vim.lsp.enable("kumosql")
```

Open `orders.sql` containing `SELECT 1 AS id` and a sibling query containing
`SELECT id FROM orders`. Use go-to-definition on `orders`. The adapter checks
the table against the query's dependencies and asks the project session for
its defining document. Simple table names and dotted names are supported.
The target is the start of the document. Keep file basenames unique within
one server. Use SQLX config for explicit model names.

Try `SELECT (1` and ask for code actions. A versioned edit offers the closing
parenthesis only if the corrected query parses. Formatting returns edits for
valid supported input. The client decides whether to apply any edit.

The server uses UTF-16 positions and ordered full or ranged changes. The smoke
test records the exchange in [test-lsp.py](../scripts/test-lsp.py), including
CRLF, a surrogate pair, a stale edit, cancellation, close and shutdown.
Requests can be cancelled while queued or running. The server checks before
returning results and between editor stages. An engine call can finish first.

The process reads framed JSON-RPC on stdin and writes responses and diagnostics
on stdout. Only open documents are in scope. No folder scan, execution, network,
log, persistent cache or file edit occurs. Limits are 8 MiB per frame, 1 MiB
per document and the default session limits. Reopen a buffer after an invalid
range or size error. Rust hosts can call `kumosql_cli::lsp::serve` with their
own streams, or directly use `kumosql::editor` and `Kumo::project()`.

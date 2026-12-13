# Inspecting a buffer or batch

Use `kumosql::editor::Editor` for read-only syntax and column lineage. Keep one editor per schema context. The host owns the cache and the cancellation tokens. No directories are scanned and no JavaScript or warehouse queries run.

```rust
use kumosql::{editor::{Budget, Editor}, Kumo};
use std::time::{Duration, Instant};

let mut editor = Editor::new(Kumo::new(), 16);
let limits = Budget {
    deadline: Some(Instant::now() + Duration::from_secs(2)),
    ..Budget::default()
};
let results = editor.batch(["SELECT 1", "SELECT (1"], &limits);
assert_eq!(results.len(), 2);
```

Run `cargo run --locked -p kumosql --example editor_batch` for a schema provider and two local inputs. `refresh_schema` takes a snapshot from a caller function. A failed refresh drops the previous schema. The cache keeps up to the requested number of source strings and analysis results in memory. Eviction is first-in, first-out. Set capacity to zero to disable caching or call `clear()` on a context change. Callers may retain a returned result beyond eviction. Entry count and per-input size bound the source text retained, but the report size also depends on the schema.

Each result has the same index as its input. The byte cap applies to each document. The absolute deadline and cancellation signal apply across the request. Clone `budget.cancellation` into the controlling thread, then call `cancel()` to discard obsolete work. Create a fresh budget for the next request. Checks run before analysis, after parsing and before publishing a result, including cache hits. Cancellation is cooperative. A running engine call can overrun the deadline until it returns. Use an isolated worker for hard execution limits.

## Rendering diagnostics

Offsets are half-open UTF-8 byte ranges in the exact SQL or SQLX supplied by the host. The parser maps locations across templates. An absent span means the scanner or analysis had no precise position. Show that diagnostic at document level.

| Code | Meaning |
| --- | --- |
| `lex_error` | The lexer could not read a token. |
| `parse_error` | The text is incomplete or invalid as a query. |
| `sqlx_error` | SQLX processing could not recover a query. |
| `unavailable` | The parsed input could not be analyzed. |
| `incomplete_lineage` | At least one dependency or output is unresolved. |

A partial report can still contain useful lineage. Syntax repair suggestions are shown only when the edited text parses. Apply a suggestion only to the same document revision and only at the user's direction. This interface never authorizes optimization. Use the separate verification and admission APIs for rewrites.

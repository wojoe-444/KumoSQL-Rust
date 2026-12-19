# Embed KumoSQL in an application

Use the Rust facade for typed results and project state. Choose the inline
protocol when a host already has SQL text and wants one JSON report.
The Rust facade and `kumosql-api` are published to crates.io from 0.3.5. The
Python package ships as wheels on GitHub releases, and the WebAssembly, C and
Arrow bindings build from a checkout.

## Rust application

Add `kumosql = "=0.4.2"` under `[dependencies]`. To try unreleased changes,
use `kumosql = { path = "/path/to/KumoSQL-Rust/crates/kumosql" }`. The independent
[example](../examples/kumo-query/src/main.rs) uses both SQL and SQLX.

```rust
use kumosql::{Kumo, editor::{Editor, Budget}};

let query = Kumo::new().query("SELECT id FROM orders").unwrap();
assert_eq!(query.tables(), ["orders"]);
let optimized = query.optimize();
if optimized.admission.permitted {
    // Inspect the admitted SQL before deciding what to do with it.
    let _sql = &optimized.sql;
}

let mut project = Kumo::project();
project.add("orders", "SELECT 1 AS id").unwrap();
let first = project.snapshot().revision();
project.update("orders", "SELECT 2 AS id").unwrap();
assert!(project.snapshot().revision() > first);

let mut editor = Editor::new(Kumo::new(), 8);
let budget = Budget { max_bytes: 65536, ..Budget::default() };
let answers = editor.batch(["SELECT 1", "SELECT (1"], &budget);
assert_eq!(answers.len(), 2);
```

- [Query API](query-api.md) caches analyses per query. Supply a schema for
  star expansion and types. Literal SQLX refs are supported. Computed
  expressions stay unresolved and templates never execute. A successful
  request can contain gaps, an inconclusive proof or a refusal. Require
  explicit admission before using a rewrite. No call above applies changes.
- [Project sessions](project-session.md) keep caller-owned documents and
  rebuild affected connected components. Loading still visits the full
  project. Schema changes can invalidate all cached analysis.
- [Editor and batch](editor.md) return ordered per-input outcomes and UTF-8
  byte ranges. Clone the budget's cancellation token for the controlling
  thread. Set an absolute deadline and a fresh budget per request. Cancellation
  takes effect between stages. Use process isolation for hard deadlines.
- [Language server](language-server.md) adapts those operations to UTF-16
  ranges in an editor. [Arrow](../bindings/arrow/README.md) copies typed
  batches for explicitly requested local evaluation.

## Migrating

Existing direct module calls continue to work with default features.
Keep using `kumosql::sql` for AST manipulation and `kumosql::rewrite` for
custom policy and declared facts. Replace separate parsing, formatting and
lineage calls with operations on one `Query` where useful. Replace repeated
project construction with `upsert`, `remove` and `snapshot`. Read answers again
after each edit. For existing CLI report schemas use [kumosql-api](embedding.md).

With defaults disabled, select modules explicitly. Use `parser` or
`formatter` for SQL alone, `dataform` for project sessions through
`kumosql::pipeline`, and `rewrite` for the query and editor APIs.
The [build measurements](feature-profiles.md) include dependency counts,
target details and reproducible commands. The parser example measured
4,332,804 bytes. Release binary size varies by target and flags.

## Hosts and verification

Run these checks from the checkout. Builds and installation may fetch tools
and dependencies. At runtime the inline protocol uses no network, file input,
warehouse, JS template execution or telemetry. The caller controls storage,
logging and whether to display results. Successful reports can contain SQL
and identifiers. Keep them out of logs. Direct file and BigQuery APIs remain
explicit opt-ins with their own safeguards.

| Host | Target exercised | Install or smoke test |
| --- | --- | --- |
| Rust | Stable Cargo on Linux, workspace Rust floor 1.90 | `cargo fetch --locked`, then `python3 scripts/test-packaged-rust.py` with Python 3.12+. The script unpacks local .crate files and runs the external application offline. |
| [Python](../bindings/python/README.md) | abi3, CPython 3.9 and 3.13 on Linux x64/arm64, Windows x64 and macOS arm64. macOS x64 is cross-built. | `maturin build --locked -m bindings/python/Cargo.toml --out dist`, then install the wheel and pytest in a clean environment and run `python -m pytest bindings/python/tests/test_protocol.py`. |
| [npm](../bindings/web/README.md) | Node 22, TypeScript and headless Chrome | From `bindings/web`, build and run `npm test` with the documented test tools and CHROME_PATH. The test installs the tarball offline. |
| [C](../bindings/c/README.md) | C11, Linux x64 shared object and ctypes | Follow the header and shared library build instructions, or run the [archive consumer steps](../.github/workflows/bindings.yml). Use the ABI's release function for every owned result. |

The [v1 protocol](inline-protocol.md) accepts up to 1 MiB of UTF-8 JSON.
Request capabilities before selecting operations. WebAssembly supports
complexity analysis and formatting. Native hosts also offer checks, lineage,
proof and rewrite. Every host runs the [corpus](../crates/kumosql-protocol/tests/corpus.json).
The [shared expected responses](../crates/kumosql-protocol/tests/portable-v1.json)
cover SQL, SQLX, Unicode, formatting and a sanitized parse failure. Unsupported
operations return an explicit error. Rebuild each host from the same revision
and review changes to expected responses before updating the fixtures.

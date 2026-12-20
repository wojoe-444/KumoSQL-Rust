### New

- **Malloy `check-malloy` subcommand and API.** Exposed `kumosql_pipeline::malloy_check` as `kumosql check-malloy <path> [--project DIR] [--schema FILE] [--models-root DIR]` with envelope `kumosql/check-malloy/v1` and embedded JSON Schema.
- **Inline `extend { ... }` in `kumosql serve` and `run_joins` in `kumosql malloy`.** `serve` now compiles `run: <source> extend { ... } -> { ... }` (and `-> view`) including inline dimensions, measures, `join_one:` declarations, `where:` filters, and `primary_key:`, while keeping unsupported constructs honestly `unknown`. `kumosql malloy` reports joins declared in `run: <source> extend { ... }` via an optional `run_joins` field and no longer emits a spurious inline-`table()` warning for them.
- **Bounded parent imports via `--models-root`.** Added `--models-root <DIR>` to `kumosql serve` and `kumosql check-malloy` (and anchored at enclosing `--project` when omitted), allowing `../` imports inside the boundary root while preventing traversal outside it.

### Changed

- **Optional `--target` when `--target-sql` is provided.** `kumosql serve --target-sql <SQL>` now defaults the logical target label to `target_sql` when `--target` is omitted; `--target` remains required without `--target-sql`.

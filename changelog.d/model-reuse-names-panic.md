### Fixed

- **`reduce` no longer panics on an opaque superset model.** When a candidate superset table was a set operation or CTE model whose output names were unknown (a `*` or an unnamed expression in its first branch), the reuse search indexed past its empty column-name list and `kumosql reduce` (including `--preview`) stopped with an `internal` error. Such a model now proposes no candidate that reads one of its columns by name, and the run completes.

### New

- **`KUMOSQL_DEBUG_PANIC=1` and a panic location line.** An `internal` error caused by a panic now adds one stderr line naming the source location of the panic (`kumosql: panic at <file>:<line>:<col>`), never its message. Setting `KUMOSQL_DEBUG_PANIC=1` keeps Rust's default panic output (message, and a backtrace with `RUST_BACKTRACE=1`) in the CLI, the Python bindings and the MCP server, for debugging on your own machine.

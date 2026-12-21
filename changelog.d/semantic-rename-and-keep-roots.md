### Fixed

- **Malloy `rename:` in `kumosql serve`.** Apply `rename: new is old` declarations in `serve` (directly, across `extends`, through joins, and in inline `extend { ... }` blocks), exposing the new name backed by the underlying column, keeping untouched columns confirmed, freeing the old name for redefinition, rejecting references to the removed original name, and rejecting collisions with existing columns. `accept:`, `except:`, and `include` remain explicitly reported as unknown.

### Changed

- **Keep roots on `verify`, `apply-plan`, and `plan-refactor`.** Match `reduce` by allowing `--usage`, `--protect-schema`, and `--protect-name` (and their `kumosql.yaml` `usage` / `protected` equivalents) to satisfy the keep-root requirement without `--keep` across the CLI, Rust API, and Python bindings.

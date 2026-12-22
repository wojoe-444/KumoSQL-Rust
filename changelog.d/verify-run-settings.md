### Fixed

- **`verify` no longer calls a changed run setting proven.** Editing what an incremental run executes (its `when(incremental(), ...)` filter or `uniqueKey`), or a `pre_operations`/`post_operations` block, left the output `unchanged` because the full-refresh query read the same. It is now `unknown`, as is each output that reads it.

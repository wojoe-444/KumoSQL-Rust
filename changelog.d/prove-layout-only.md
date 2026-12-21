### Fixed

- **`prove` reads a layout-only edit as the same query.** A pair that differs only in whitespace, comment spacing or keyword case is now `proven` (method `identical`), also for window functions and nondeterministic expressions that the prover alone leaves `unknown`. The result records that the two sources differ only in layout, which says nothing about two executions returning the same rows.

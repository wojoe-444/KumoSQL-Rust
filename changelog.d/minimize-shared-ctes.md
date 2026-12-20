### Changed

- **A fold shares one `WITH` table when a reader reads the folded table more than once.** `minimize` and `reduce` now also try a fold that adds a single `WITH <name> AS (...)` table to the reader (first in its own `WITH`, under a name that cannot capture or shadow another) instead of copying the body at every read, and keep it when it is proved and cheaper. A reader that reads the table once keeps the inline form. The shared form is a separate move, `fold A into B (shared WITH)`, and excluding `fold A into B` excludes it too. Every candidate is proved as before. A `--resume` state saved by an earlier version is refused once, because the set of moves changed. See [the CLI guide](docs/cli.md#reduce-and-minimize-shared-with-tables-and-column-sources).

### New

- **`minimize --compiled`, and column lists from the compiled graph or the project's own SQL.** A table the search reads that has no `--schema` entry takes its column names from the compiled graph, then from what the project's SQL defines, so a fold that used to need `--schema` can go through. Only names move: such a list is never a key or a NOT NULL column. `reduce` and `minimize` report `column_sources: {declared, compiled, inferred, unknown}` (additive in `kumosql/reduce/v1` and `kumosql/minimize/v1`), and `minimize` takes `--compiled FILE` (`--compiled-graph`; Python `compiled=`) like the project commands.

### New

- **`impact` lists more readers.** `--reports FILE` adds the dashboards and reports of a report dependency file. `--jobs` now also lists the tables that jobs built from the target (`observed`) and counts the queries that read it (`queried`), and the history needs no query text. `--select`, `--tag` and `--folder` limit the listed models.
- **`pipeline-graph --jobs`** adds the reads of a job history export as edges, with when each was first and last seen.
- **`check --facts`** declares keys and `NOT NULL` columns, so `check --fail-on ties` no longer fails for an order that a key makes unique.

### Fixed

- **Job history of scripts.** `shared-logic`, `filter-pushdown` and `coverage` with `--jobs` now follow a script's temporary tables to the tables it read and wrote.

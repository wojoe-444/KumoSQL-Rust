### Fixed

- **`shared-core` recommends the canonical table you already have.** Joins are now followed through `UNION` branches and models too large to inline, grouped and `QUALIFY ROW_NUMBER() = 1` tables can be the base when their grain serves the consumers, and an existing fact or dimension table is preferred over a new table or an ad-hoc report. `base.columns_to_add` lists what it lacks.

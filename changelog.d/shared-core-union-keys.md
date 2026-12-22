### Fixed

- `kumosql shared-core` recognises a fact built over a `UNION ALL` of entities. A `NULL` placeholder in one branch no longer hides where a column comes from, a join on a key the branches take from different tables is followed per branch, and joins count by how many models write them when an existing base is chosen.

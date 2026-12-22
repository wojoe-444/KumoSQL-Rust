### New

- **`--views PATH`** in `lineage`, `impact`, `unused-columns`, `change-report` and nine other commands gives the views that only the warehouse defines: `.sql` files with `CREATE VIEW` statements, or an `INFORMATION_SCHEMA.VIEWS` export. Lineage goes on through them, and the views that read your tables count as readers. The `views` key of `kumosql.yaml` does the same. Before, a trace stopped at such a view unless a Rust host read its definition from BigQuery.
- **`with_saved_views`** in `kumosql_pipeline::view_definitions` does this in Rust.

### Changed

- **`EdgeSource`** has a new variant, `Views`. The `source` of an edge in `lineage` and `impact` can be `views`.

### Fixed

- **`SELECT *` models with a `--schema` snapshot.** A model whose own query cannot be expanded (a star over an unlisted table, templated or unreadable SQL) but whose columns the schema lists now ends column lineage at itself, so table profiles, lineage and metric definitions read its columns instead of reporting `unexpanded_star` or `unparsed_model`. Computed columns keep their formulas and unlisted columns stay unknown.
- **Stars over listed tables.** A reference and a schema name that differ only by the project (`raw.orders` and `project.raw.orders`) now match in a loaded project, stars in `UNION` branches and joined CTEs expand in table profiles, and a `* REPLACE` over an unlisted table keeps the replaced column's formula.

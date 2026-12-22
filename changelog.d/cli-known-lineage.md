### New

- **`--known-lineage FILE` states where the columns of a table come from when no SQL does.** `impact` missed every model behind a table that a Spark or Python job builds. `lineage`, `impact`, `unused-columns`, `schema-change`, `change-report`, `ci-check`, `mcp serve` and `mcp call` take the option, or the `known_lineage` key of `kumosql.yaml`. The answer lists the tables it used, and a column that the file does not state stays unknown. In Rust: `kumosql_pipeline::known_lineage` and `Pipeline::partial_lineage`.

### Fixed

- **`schema-change` finds the readers of a table that the project does not declare.** It answered that nothing breaks, with `complete: true`, when a model named such a table directly in its SQL.

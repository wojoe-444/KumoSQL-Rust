### New

- **Semantic catalog and OpenMetadata export (`kumosql-assets`).** Added `semantic_catalog` (`kumosql/catalog/v1` YAML/JSON parsing, recursive directory merging, validation, and source cross-checks) with its Draft 2020-12 JSON Schema at `crates/kumosql-api/schemas/v1/requests/catalog.schema.json`, plus `openmetadata_export` for deterministic, reproducible OpenMetadata JSON export that round-trips dashboards, data models, and lineage back through `asset_index::openmetadata::import_openmetadata`.

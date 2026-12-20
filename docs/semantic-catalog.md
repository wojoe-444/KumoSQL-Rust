# Semantic catalog and OpenMetadata export

Use `kumosql::assets::semantic_catalog` to load, merge, validate, and cross-check thin, reference-only governance catalogs (`kumosql/catalog/v1`). Use `kumosql::assets::openmetadata_export` to export a validated catalog into deterministic OpenMetadata JSON.

Everything runs locally with no network calls, no randomness, and no timestamps.

## Design

Catalog YAML and JSON files hold governance metadata only: domains, ownership, certification tiers, glossary terms, table tags, and lightweight dashboard references. Query logic stays in `.malloy` and `.sqlx` files; `kumosql/catalog/v1` carries no embedded SQL or Malloy code bodies and rejects unknown fields.

The JSON Schema (Draft 2020-12) ships at `crates/kumosql-api/schemas/v1/requests/catalog.schema.json`.

## Example (`kumosql/catalog/v1`)

```yaml
schema: kumosql/catalog/v1
domains:
  - name: commerce
    display_name: Commerce
    description: Core storefront orders and revenue reporting.
    owner: analytics-team
glossary:
  - name: net_revenue
    description: Order revenue net of refunds.
    domain: commerce
    owner: analytics-team
    synonyms: [revenue]
tables:
  - name: shop.orders
    display_name: Orders
    domain: commerce
    owner: analytics-team
    tier: certified
    tags: [core]
    glossary_terms: [net_revenue]
metrics:
  - name: revenue
    display_name: Revenue
    domain: commerce
    owner: analytics-team
    tier: certified
    group: finance
    source_ref: orders.revenue
    tags: [kpi]
    synonyms: [net_revenue]
dashboards:
  - name: commerce_overview
    display_name: Commerce Overview
    domain: commerce
    owner: analytics-team
    tables: [shop.orders]
    metrics: [revenue]
    tags: [executive]
```

## Loading, merging, and validation

- `parse_catalog_yaml` / `parse_catalog_json` parse a single document and verify `schema: "kumosql/catalog/v1"`.
- `load_catalog_file` reads, parses, and validates a single `.yaml`, `.yml`, or `.json` file.
- `load_catalog_dir` recursively reads all `.yaml`, `.yml`, and `.json` files under a directory in deterministic POSIX relative path order, merges them, and validates the combined catalog.
- `SemanticCatalog::validate` checks schema identity, empty names, duplicate names per entity kind, dotted `source_ref` syntax, and dangling `domain`, `glossary_terms`, and `related_terms` references.
- `SemanticCatalog::check_against_sources` runs `validate` and checks `metrics[].source_ref` and `tables[].name` against caller-supplied sets of known Malloy `source.measure` references and project table names.

## Deterministic OpenMetadata export

`export_openmetadata(&catalog)` validates the catalog and produces an `OpenMetadataExport` containing `domains`, `glossary_terms`, `metrics`, `tables`, `dashboards`, `data_models`, and `lineage`.

- Entity IDs are deterministic RFC 4122-formatted UUIDs computed with SHA-256 from `(entity_type, fully_qualified_name)` via `deterministic_entity_id`.
- Output collections, tags, synonyms, nodes, and lineage edges are sorted deterministically so diffs and snapshots are reproducible.
- `OpenMetadataExport::to_records()` extracts the `dashboards`, `data_models`, and `lineage` slice accepted by `kumosql::assets::asset_index::openmetadata::import_openmetadata` for round-trip report-dependency import.

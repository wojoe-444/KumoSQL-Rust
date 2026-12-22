# Semantic catalog and OpenMetadata export

Use `kumosql::assets::semantic_catalog` to load, merge, validate, and cross-check thin, reference-only governance catalogs (`kumosql/catalog/v1`). Use `kumosql::assets::openmetadata_export` to export a validated catalog into deterministic OpenMetadata JSON, and `kumosql::assets::openmetadata_import` (or `kumosql catalog import`) to build a catalog from local OpenMetadata entity files.

Everything runs locally with no network calls, no randomness, and no timestamps.

## Design

Catalog YAML and JSON files hold governance metadata only: domains, ownership, certification tiers and tags, glossary terms, table tags, lightweight dashboard references, and the optional entries below. Query logic stays in `.malloy` and `.sqlx` files. The one piece of code text a catalog may carry is a metric's `expression`, recorded from an external catalog as opaque reference text: KumoSQL never parses or runs it. Unknown fields are rejected everywhere except inside `extensions`.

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

## Optional entries

Every field below is optional and additive: a catalog that does not use them parses, validates, and exports exactly as before.

```yaml
schema: kumosql/catalog/v1
tables:
  - name: shop.orders
    certification: Certification.Gold      # certification tag
    extensions: {grain: one row per order} # kept verbatim
metrics:
  - name: margin
    description: Revenue minus cost.
    expression:                             # instead of source_ref; never parsed or run
      code: SUM(revenue) - SUM(cost)
      language: SQL
column_descriptions:
  - table: shop.orders
    column: order_id
    description: Order identifier.
  - table: shop.orders
    column: address.city                    # a nested field, as a dotted path
    description: City of the shipping address.
  - column: region                          # no table: the column wherever it appears
    description: Sales region code.
measure_descriptions:
  - source_ref: orders.revenue
    description: Net order revenue in USD.
metric_groups:
  - name: finance
    description: Finance KPIs.
    owner: finance-team
    metrics: [margin]
pipelines:
  - name: nightly_orders
    description: Rebuilds the order marts.
    owner: data-eng
    schedule: daily at 02:00 UTC           # descriptive only
    produces: [shop.orders]
data_products:
  - name: commerce_kpis
    description: Governed commerce KPIs.
    owners: [analytics-team, finance-team]
    domain: commerce
    tables: [shop.orders]
    metrics: [margin]
    output_specs: [commerce_summary]
extensions:
  layout: {models: models, metrics: metrics}
```

- `column_descriptions` is a list of `{table, column, description}`. `table` is optional; `column` may be a dotted path into a nested field. Table names may themselves contain dots, which is why the table and the column are separate fields.
- `measure_descriptions` is a list of `{source_ref, description}` keyed by the same `<source>.<measure>` references as `metrics[].source_ref`.
- `metric_groups` name groups of `metrics[]` entries, with a description, owner and domain.
- `pipelines` name pipelines, the models or tables they produce, an owner, and a schedule description.
- `data_products` bundle tables, metrics and output spec names under a domain and a list of owners.
- `certification` (domains, tables, metrics, data products) is a certification tag such as `Certification.Gold`.
- A metric needs `source_ref` unless it carries an `expression`; a metric with neither is still a parse error, as before.
- `extensions` (catalog-wide, and on every entity, group, pipeline and data product) holds arbitrary YAML or JSON values that are carried verbatim through parsing, merging and serialization and are never interpreted as SQL or any other code.

## Loading, merging, and validation

- `parse_catalog_yaml` / `parse_catalog_json` parse a single document and verify `schema: "kumosql/catalog/v1"`.
- `load_catalog_file` reads, parses, and validates a single `.yaml`, `.yml`, or `.json` file.
- `load_catalog_dir` recursively reads all `.yaml`, `.yml`, and `.json` files under a directory in deterministic POSIX relative path order, merges them, and validates the combined catalog. Catalog-wide `extensions` keys merge; the same key with two different values is a `conflicting_extension` error.
- `read_catalog_paths` reads files and folders into one catalog and does not validate it. `kumosql catalog check <path>...` prints the findings of `validate` for the whole.
- `SemanticCatalog::validate` checks schema identity, empty names, duplicate names per entity kind, dotted `source_ref` syntax, and dangling `domain`, `glossary_terms`, and `related_terms` references. For the optional entries it also reports duplicate or blank column descriptions, duplicate or non-dotted measure descriptions, duplicate metric groups, pipelines and data products, their dangling domains, and metric groups that name an unknown metric.
- `SemanticCatalog::check_against_sources` runs `validate` and checks `metrics[].source_ref`, `measure_descriptions[].source_ref`, and `tables[].name` against caller-supplied sets of known Malloy `source.measure` references and project table names. `kumosql catalog check <path>... --malloy DIR --project DIR` runs it on Malloy files and a Dataform project.
- `SemanticCatalog::metric_description` returns a metric's description, else the description of its `source_ref` measure; `table_column_descriptions` returns the column descriptions of one table.

Semantic coverage (`kumosql_analysis::semantic_coverage`) ignores the empty `source_ref` of an expression-only metric instead of reporting it as missing.

## Deterministic OpenMetadata export

`export_openmetadata(&catalog)`, or `kumosql catalog export <path>...`, validates the catalog and produces an `OpenMetadataExport` containing `domains`, `glossary_terms`, `metrics`, `tables`, `dashboards`, `data_models`, and `lineage`, plus `data_products` and `pipelines` when the catalog has them (the keys are absent otherwise).

- Entity IDs are deterministic RFC 4122-formatted UUIDs computed with SHA-256 from `(entity_type, fully_qualified_name)` via `deterministic_entity_id`.
- Output collections, tags, synonyms, nodes, and lineage edges are sorted deterministically so diffs and snapshots are reproducible.
- Column descriptions with a `table` become that table's `columns` (`name`, `description`, `dataType: UNKNOWN`). Descriptions without a table name no table and are not exported.
- A metric without a description takes its `source_ref` measure's description, also in dashboard data models.
- `certification` becomes OpenMetadata's `certification.tagLabel`; a metric `expression` becomes `metricExpression` (`code`, and `language` when given).
- Data products become `dataProduct` entities with `owners`, `domain`, `tags`, and `assets` (table and metric references); output spec names go to `extension.outputSpecs`. Pipelines become `pipeline` entities with `extension.schedule` and `extension.produces`.
- An entity's `extensions` go to its `extension.kumosqlExtensions`. Metric groups, column descriptions without a table, and catalog-wide `extensions` have no OpenMetadata counterpart and are not exported.
- `OpenMetadataExport::to_records()` extracts the `dashboards`, `data_models`, and `lineage` slice accepted by `kumosql::assets::asset_index::openmetadata::import_openmetadata` for round-trip report-dependency import.

## Importing OpenMetadata

`import_openmetadata_paths(&paths)`, `kumosql catalog import <path>...` and the Python `kumosql.catalog_import(paths)` read OpenMetadata entity documents from local files and build a `kumosql/catalog/v1` catalog. They read only the paths given: nothing is fetched over the network, and nothing is written. `import_openmetadata_documents` does the same for documents already in memory, and `parse_openmetadata_text` parses one JSON or YAML text.

A file may hold one entity, a list, an OpenMetadata API list response (`{"data": [...]}`), several YAML documents, or a bundle written by `export_openmetadata`. A folder is read recursively (`.json`, `.yaml`, `.yml`) in sorted POSIX relative path order. The entity type comes from `type` (or `entityType`), the bundle key, or the fields only that type has (for example `metricExpression`, `columns`, `glossary`, `assets`).

| OpenMetadata | Catalog |
| --- | --- |
| `domain`, `glossaryTerm`, `metric`, `table`, `dashboard`, `dataProduct`, `pipeline` entities | `domains`, `glossary`, `metrics`, `tables`, `dashboards`, `data_products`, `pipelines` |
| `fullyQualifiedName` (else `name`) | `name` |
| `displayName`, `description` | `display_name`, `description` |
| `domain` / `domains[]` | `domain` (the first; others in `extensions.additional_domains`). A referenced domain that is not imported becomes a plain domain entry |
| `owners[]` (or the older `owner`) | `owner` (the first; others in `extensions.additional_owners`); all of them for a data product |
| `tags[]` | `tags`, and a table's glossary-sourced tags as `glossary_terms` |
| `certification.tagLabel.tagFQN` | `certification` |
| table `columns[].description` (nested `children` as dotted paths) | `column_descriptions` |
| metric `metricExpression.code` and `.language` | metric `expression` (opaque text) |
| glossary `synonyms`, `relatedTerms` | `synonyms`, `related_terms` |
| data product `assets[]` of type table or metric | `tables`, `metrics` |
| dashboard `dataModels[]` (resolved against imported data models) and table-to-dashboard lineage documents | dashboard `metrics`, `tables` |
| pipeline `scheduleInterval` | `schedule` |
| exporter custom properties (`extension.sourceRef`, `tier`, `group`, `synonyms`, `outputSpecs`, `schedule`, `produces`, `kumosqlExtensions`) | the matching catalog fields |

Nothing is dropped silently:

- Fields with no catalog counterpart (for example `tableType`, `metricType`, `experts`, other custom properties under `extension`, and column details such as `dataType`) go to the entity's `extensions`.
- Server-managed bookkeeping fields (`id`, `href`, `version`, `updatedAt`, `updatedBy`, `changeDescription`, `incrementalChangeDescription`, `deleted`, `followers`, `votes`, `usageSummary`, `lifeCycle`, `profile`, `sampleData`) are left out and counted in `ignored_fields`, as are the fields of a data model beyond its column names.
- Entities that cannot be imported (an unsupported or unknown type, no name, `deleted: true`, a duplicate, a data model no imported dashboard references) are listed in `skipped` with the file and a reason.
- The imported catalog is validated and the findings are reported, not raised: a metric with neither a `sourceRef` nor an expression, or a table tagged with a glossary term that was not imported, shows up in `findings`.

Lists are sorted, so the result is deterministic. Importing, exporting with `export_openmetadata`, and importing again gives the same catalog for every supported field; a catalog that uses only exported fields comes back unchanged from export then import.

Errors name the file and, for a parse error, a line and column, never the file's content.

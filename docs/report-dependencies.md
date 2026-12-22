# Import report dependencies

Use `kumosql::assets::asset_index::reports` to describe reads by dashboards, workbooks, scheduled reports, and other reporting assets when their SQL is unavailable. Convert a platform export to this JSON with a script, or write it by hand. Import and analysis run locally. The API reads only the inputs you pass it, and the optional asset index writes to the local file you select. `kumosql asset-index add --reports FILE` adds such a file to a [saved asset index](cli.md#the-asset-index-and-renames).

## Version 1 JSON

A document contains `version: 1` and an array of `dependencies`. Each dependency describes one asset reading one table. Use the same asset `id` and `kind` in declarations for the same asset, and use a display `name` for reviewers. The kind is a caller-chosen string, such as `dashboard`, `workbook`, or `scheduled_report`.

Set `table` to an unquoted warehouse name in `project.dataset.table` form. Set `provenance.source` to a description or filename a reviewer can recognize and `provenance.captured_on` to a YYYY-MM-DD date. An adapter can include `provenance.catalog_entities` entries with an `id`, `kind`, and optional `qualified_name` to preserve catalog identities.

List known reads in `columns`. Each entry has a `name` or dotted field path and an optional `role`. Supported roles are `calculation`, `filter`, `join`, `grouping`, `projection`, and `ordering`. Repeat a column with different roles if it serves several purposes. Set `coverage` for this asset and table to one of the following.

| Coverage | What the caller knows |
| --- | --- |
| `unknown` | The asset reads the table, and coverage is unverified. This is the default. |
| `partial` | Some usages are known, and the list can omit others. |
| `complete` | The list covers all column usages, including columns used only in conditions. An empty list means the read uses no particular column. |

A synthetic sales dashboard export names its input table.

```json
{
  "version": 1,
  "dependencies": [{
    "asset": {"id": "sales-dashboard", "kind": "dashboard", "name": "Sales dashboard"},
    "table": "analytics.sales.orders",
    "provenance": {"source": "dashboard-export.json", "captured_on": "2026-11-12"}
  }]
}
```

The sales team reviews the same dashboard and supplies a second declaration.

```json
{
  "version": 1,
  "dependencies": [{
    "asset": {"id": "sales-dashboard", "kind": "dashboard", "name": "Sales dashboard"},
    "table": "analytics.sales.orders",
    "coverage": "complete",
    "columns": [
      {"name": "order_date", "role": "filter"},
      {"name": "net_amount", "role": "calculation"}
    ],
    "provenance": {"source": "sales-team-review.json", "captured_on": "2026-11-14"}
  }]
}
```

Dropping `order_date` is `PossiblyAffected` for the dashboard with only the export. After adding the review, the result is `Affected`, and `matched_columns` identifies the filter. Dropping `currency` yields no impact from that read after adding the review because the complete list omits it. If both documents are supplied, a matching column in any declaration counts as positive evidence. If none matches, a complete declaration resolves the uncertainty from table-only or partial declarations for the same asset and table.

## Use on the command line

`kumosql impact` takes these files with `--reports`, which is repeatable:

```sh
kumosql impact . --target analytics.sales.orders.order_date --reports dashboard-export.json --reports sales-team-review.json
```

The `reports` array of the answer has one entry per asset and table that the change affects. `kumosql report-dependencies` writes such a file from saved OpenMetadata responses.

## Use in Rust

Pass parsed declarations to the change-impact API alongside the pipeline. If you already use a pipeline `Boundary`, attach them with `Boundary::with_report_dependencies` and call `Boundary::assess_change` with the same change parameters.

```rust
use std::path::Path;

use kumosql::assets::asset_index::reports::ReportDependencies;
use kumosql::pipeline::{
    assess_change_with_reports, ChangeImpact, ChangeKind, ImpactOptions, Pipeline,
};

fn impact(pipeline: &Pipeline) -> Result<ChangeImpact, Box<dyn std::error::Error>> {
    let mut reports = ReportDependencies::read_json(Path::new("dashboard.json"))?;
    reports.extend(ReportDependencies::read_json(Path::new("sales-team-review.json"))?);
    Ok(assess_change_with_reports(
        pipeline,
        ChangeKind::DropColumn,
        "analytics.sales.orders",
        Some("order_date"),
        &[],
        &ImpactOptions::default(),
        &reports,
    )?)
}
```

`ChangeImpact::reports` contains structured results per asset and table, with the effect, directly matched columns and their roles, and the supporting declarations and dates. Reports that read a downstream model also appear when pipeline analysis identifies a break or possible effect on that model. Use fully qualified names to distinguish projects. If a short change target matches multiple qualified names, `PipelineError::AmbiguousReportTable` lists the candidates. A report on `archive.sales.orders` remains attached to that table.

To persist declarations, call `AssetIndex::import_report_dependencies(snapshot_id, &reports)`. Use distinct snapshot IDs to retain evidence from different sources. Reimporting an ID replaces that snapshot, and importing an empty document for the ID clears its reads. The index exposes the report as a declared reader. Call `AssetIndex::report_dependencies()` to recover the evidence and pass it to the impact API.

## Import saved OpenMetadata responses

`kumosql::assets::asset_index::openmetadata::import_openmetadata` accepts saved GET response objects. Put individual objects in the `dashboards`, `data_models`, `pipelines`, and `lineage` arrays of `OpenMetadataRecords`. The first three arrays supply identities, display names, and dashboard-to-data-model links. From lineage responses, the adapter reads `entity`, `nodes`, and the `upstreamEdges` and `downstreamEdges` arrays. Supply individual objects if an export wraps them in a paginated list. [OpenMetadata lineage schema](https://github.com/open-metadata/OpenMetadata/blob/main/openmetadata-spec/src/main/resources/json/schema/type/entityLineage.json) · [OpenMetadata dashboard schema](https://github.com/open-metadata/OpenMetadata/blob/main/openmetadata-spec/src/main/resources/json/schema/entity/data/dashboard.json)

The adapter recognizes these paths.

- A table directly upstream of a dashboard, dashboard data model, or pipeline.
- A table upstream of a dashboard data model used by a dashboard, linked by either a lineage edge or the dashboard's `dataModels` references.
- A table-to-table edge with a pipeline in `lineageDetails.pipeline`. That pipeline is a reader of the source table.

On the command line, `kumosql report-dependencies` does the conversion. Save the responses in one JSON file with the four arrays, and give each catalog table its warehouse name in a JSON object.

```sh
kumosql report-dependencies openmetadata.json --captured-on 2026-11-12 --tables tables.json --output reports.json
kumosql asset-index add --reports reports.json
```

```json
{"warehouse.prod.sales.purchase": "analytics.sales.orders"}
```

The command fetches nothing. A table that `--tables` does not name is listed in `unmapped`, the exit status is 3 and no file is written, so a first run without `--tables` lists every name to fill in. An existing output file is never replaced.

Read endpoints have to resolve by ID in the supplied records. Give each participating source table a `fullyQualifiedName` and provide an explicit mapping from that exact catalog name to its warehouse name. A missing mapping is an error of `import_openmetadata`, and `import_mapped_openmetadata` returns the names without one beside the reads it could convert. The adapter preserves the IDs of the asset, source table, and other entities supporting the read.

For example, saved responses might contain the following objects. The synthetic catalog table `warehouse.prod.sales.purchase` maps to `analytics.sales.orders`.

```json
{
  "dashboards": [{"id": "sales-dashboard", "name": "sales", "displayName": "Sales dashboard"}],
  "lineage": [{
    "entity": {"id": "orders-table", "type": "table", "fullyQualifiedName": "warehouse.prod.sales.purchase"},
    "nodes": [{"id": "sales-dashboard", "type": "dashboard"}],
    "downstreamEdges": [{"fromEntity": "orders-table", "toEntity": "sales-dashboard"}]
  }]
}
```

```rust
use std::collections::BTreeMap;
use std::path::Path;

use kumosql::assets::asset_index::openmetadata::{import_openmetadata, OpenMetadataRecords};
use kumosql::assets::asset_index::reports::ReportDependencies;

fn catalog_reports() -> Result<ReportDependencies, Box<dyn std::error::Error>> {
    let records: OpenMetadataRecords =
        serde_json::from_str(&std::fs::read_to_string("openmetadata.json")?)?;
    let table_map = BTreeMap::from([(
        "warehouse.prod.sales.purchase".to_string(),
        "analytics.sales.orders".to_string(),
    )]);
    let mut reports = import_openmetadata(
        &records, &table_map, "openmetadata.json", "2026-11-12".parse()?,
    )?;
    reports.extend(ReportDependencies::read_json(Path::new("sales-team-review.json"))?);
    Ok(reports)
}
```

If an edge lists `lineageDetails.columnsLineage[].fromColumns` under its exact source table name, those columns are imported with partial coverage and no role. Other reads have unknown coverage, including a dashboard read inferred through its data model. A data model's output column list and saved SQL do not supply column usage. Add a version 1 declaration with the same table, entity ID, and asset kind (`dashboard`, `data_model`, or `pipeline`) to supply roles or more complete coverage. The same impact API consumes both sources.

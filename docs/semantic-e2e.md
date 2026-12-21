# Semantic layer repository layout

A Dataform project with a Malloy semantic layer can declare every semantic input once in `kumosql.yaml`, so `malloy`, `check-malloy`, `serve`, `cube-plan`, `plan-refactor`, and the MCP tools (`check_fd_contracts`, `check_stand_ins`, `semantic_coverage`, `cube_plan`) all read the same paths without repeating flags.

See [config.md](config.md#semantic-paths) for full precedence rules and [mcp-server.md](mcp-server.md#semantic-tools-and-kumosqlyaml) for MCP tool arguments.

## Expected layout

```text
repo/
  kumosql.yaml
  workflow_settings.yaml
  definitions/
    sources/                  # Dataform declarations
    staging/                  # Staging models
    marts/                    # Conformed dims/facts & aggregates
    reporting/                # Downstream reporting models
    assertions/               # Dataform assertions
  includes/                   # Dataform JS helpers
  semantic/
    models/                   # Malloy sources and named queries
      dimensions/
      facts/
      queries/
      runs/                   # Excluded via semantic.ignore when desired
    output_specs/             # kumosql/output-spec/v1 YAML/JSON specs
    sources/                  # Source docs ({source, table}) for semantic.logical_tables
    fd_specs/                 # Header-less FD specs or kumosql/fd-contract/v1 files
    equivalences.yaml         # Header-less equivalence file or kumosql/stand-in/v1 files
    catalog/                  # kumosql/catalog/v1 catalog files
    dashboards/               # Optional BI dashboard lists for semantic_coverage
    profiles/
      schema_snapshot.json    # Column/table schema snapshot
```

## Minimal `kumosql.yaml`

```yaml
project_dir: .
schema: semantic/profiles/schema_snapshot.json
semantic:
  models: semantic/models
  output_specs: [semantic/output_specs]
  contracts: [semantic/fd_specs, semantic/equivalences.yaml]
  catalog: semantic/catalog
  logical_tables: [semantic/sources]
  ignore: ["runs/**"]
```

- Paths in `kumosql.yaml` are relative to the config file's directory.
- `semantic.logical_tables` maps semantic source names (such as `dim_store` or `fact_orders`) to table names (such as `retail.stores` or `retail.orders`) using `{source, table}` documents or `{name: table}` mappings.
- Contract tools (`check_fd_contracts`, `check_stand_ins`) and stand-in rewrites (`reduce`, `verify`, `apply-plan`, `plan-refactor`) apply `semantic.logical_tables` by default, and then resolve the resulting table names through the project's Dataform naming settings (`datasetSuffix`, `namePrefix`, etc.). Explicit arguments (`--logical-tables`, `logical_tables=`, `logical_tables_text=`) replace the configured list.
- `semantic.ignore` is merged after top-level `malloy_ignore` and excludes matching `.malloy` paths (for example ad-hoc query files under `runs/**`) from model discovery and `check-malloy`.

## End-to-end commands

```sh
kumosql malloy
kumosql check-malloy --project . --schema semantic/profiles/schema_snapshot.json
kumosql serve semantic/models/runs/revenue_by_region.malloy --target retail_reporting.region_sales
kumosql cube-plan
kumosql mcp call . check_fd_contracts
kumosql mcp call . check_stand_ins
kumosql mcp call . semantic_coverage --arguments coverage.json
kumosql plan-refactor --keep auto --admit data --max-seconds 300
```

From Python, pass `config="kumosql.yaml"` to `kumosql.mcp_call(...)`, `kumosql.read_malloy(...)`, or `kumosql.cube_plan_outputs(...)`, or pass `logical_tables=[...]` explicitly to `kumosql.verify(...)`, `kumosql.apply_plan(...)`, and `kumosql.plan_refactor(...)`.

## Synthetic fixture

The CLI integration test suite exercises this full layout offline against `crates/kumosql-cli/tests/fixtures/semantic_e2e/` in `crates/kumosql-cli/tests/integration/semantic_e2e.rs` (including Dataform `datasetSuffix` resolution, logical table overrides, budget exhaustion via `--max-seconds`, and `mcp call`).

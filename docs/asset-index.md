# Workbooks, notebooks, and the asset index

Inspect a Tableau workbook or a Jupyter notebook from the command line.

```sh
kumosql workbook find sales.twb "Profit Ratio"
kumosql workbook tables sales.twb
kumosql notebook timeline analysis.ipynb --errors-only
```

`workbook show` can narrow its output to a sheet or data source. `workbook patch` previews field renames, data-source swaps, and formatting changes. The workbook is parsed again to verify the change. Use `--output PATH` for a copy or `--apply` to edit the workbook.

Build a local inventory to answer questions across projects, jobs, and documents.

```sh
kumosql assets ingest dataform path/to/project --index assets.json
kumosql assets readers p.d.orders --since 90d --index assets.json
kumosql rename-asset p.d.orders orders_v2 --index assets.json --plan -o rename.json
kumosql rename-asset --apply rename.json
```

Review the readers report's coverage and the rename plan before applying it. A rename relies on references already recorded by the index. It verifies each affected file against its recorded hash before writing. Use `rename-asset --check rename.json` to look for old names after the change. See the [command reference](../README.md#bi-workbooks-notebooks-and-the-asset-index) for more input types and handling of workbooks, ambiguous names, and generated files.

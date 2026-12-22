# Workbooks, notebooks, and the asset index

On the command line, `kumosql workbook`, `kumosql notebook timeline`, `kumosql asset-index` and `kumosql rename-asset` do what this page describes; see [workbooks and notebooks](cli.md#workbooks-and-notebooks) and [the asset index and renames](cli.md#the-asset-index-and-renames).

Use `kumosql::assets::bi_workbook::open_workbook` to open a Tableau workbook and inspect its fields and table references. Use `kumosql::assets::notebook_text::read_notebook` to inspect a local Jupyter notebook's cells and outputs.

Use `kumosql::assets::bi_metrics` to read a workbook's calculated fields as metric definitions and compare them with warehouse columns and with each other (`kumosql metric-candidates --assets`); it reads the files offline. See [BI calculated fields](metric-consistency.md#bi-calculated-fields).

Use `kumosql::assets::asset_index` to index Dataform or SQL assets, inspect their readers and writers, and resolve references. The `asset_index::rename` module separates planning, applying, and checking a table rename. Review the local files in the plan before applying it.

Stored procedures are followed within one ingest. `ingest_notebooks` reads every `%%bigquery` cell of every notebook it is given, and `ingest_sql_jobs` reads every SQL file of the folder, so a `CALL` in one cell or file runs the procedure another cell or file defines: the call's reads and writes are those of the procedure body. Pass the notebooks or files that define procedures in the same call as the ones that call them. A procedure defined nowhere in that input stays an unread statement and is reported as a gap.

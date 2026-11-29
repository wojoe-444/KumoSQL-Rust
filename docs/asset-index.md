# Workbooks, notebooks, and the asset index

Use `kumosql::assets::bi_workbook::open_workbook` to open a Tableau workbook and inspect its fields and table references. Use `kumosql::assets::notebook_text::read_notebook` to inspect a local Jupyter notebook's cells and outputs.

Use `kumosql::assets::asset_index` to index Dataform or SQL assets, inspect their readers and writers, and resolve references. The `asset_index::rename` module separates planning, applying, and checking a table rename. Review the local files in the plan before applying it.

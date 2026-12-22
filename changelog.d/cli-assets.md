### New

- **`kumosql workbook` reads and changes Tableau workbooks.** `view`, `find` and `tables` show the fields, formulas, custom SQL and warehouse tables of a workbook. `patch` renames a field, moves a data source to other tables, or sets a color or number format; it writes only with `--apply` or `--output FILE`. `kumosql notebook timeline` shows the cells and outputs of a notebook. See [workbooks and notebooks](docs/cli.md#workbooks-and-notebooks).
- **`kumosql asset-index` saves who reads, writes, owns and names each table.** It reads Dataform projects, scheduled SQL, job history, workbooks, notebooks and docs into one local file, answers questions about a table, and makes the file `kumosql mcp serve --asset-index` reads. Until now only library code could make it.
- **`kumosql rename-asset` renames a table everywhere it is named.** It shows a plan, writes it with `--apply`, and exits with status 3 while an old name is left.
- **`kumosql catalog check` and `catalog export`** validate semantic catalog files as a whole and print them as OpenMetadata entities.

### Fixed

- Messages of the asset index, workbook patches and MCP server that told you to use library modules or flags that do not exist now name commands you can run.

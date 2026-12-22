### New

- **`kumosql script-lineage` traces every column that a BigQuery script writes.** It follows `IF`, loops, exception handlers, `MERGE`, temporary tables, `CALL` and `EXECUTE IMMEDIATE`, and lists the sources, the conditions and the writes of each column. The lineage is whole, or the report names the missing record and the option that supplies it. See [script lineage](docs/cli.md#script-lineage).
- **`kumosql lineage --project DIR` traces columns in a Dataform project folder** without a compiled graph. `--root 'proj.raw.*'` says where traces are meant to end, `--table-statuses` lists what produces each table or why nothing does, and `--writers TABLE` lists every job statement that writes a table.

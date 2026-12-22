### New

- **Proofs with the declarations of a project.** `prove`, `prove-backend`, `query-containment`, `difference`, `rewrite`, `optimize`, `canonicalize`, `simplify-fd`, `sample-check`, `sample-data` and `contracts-withdraw` take `--project DIR` and `--compiled FILE`: the columns, types and keys that a Dataform project declares count, without a schema file. See [declarations from a project](docs/cli.md#declarations-from-a-project).
- **`fingerprint-sql` compares two states of a project.** `--after-project` gives the edited project, `--one-query` writes one query for all tables, and `--after-dataset-suffix`, `--after-table-prefix`, `--after-table-suffix` and `--after-gcp-project` (with their `--before-` forms) find the tables of a development run.
- **`schema-change` lists more.** `tables` has the tables that were added or removed, with the readers of a removed one. `nested_fields` has the changed fields inside `STRUCT` columns, and `--rename TABLE.OLD=NEW` says that a column was renamed.
- **`eval --table NAME=FILE` and `eval --table-function FILE`** read rows and table functions from files.
- **`check-malloy` knows more about the tables.** It uses the grain of the project's models, and takes `--assume-grain`, `--column-attributes`, `--docs` and `--profiles`.
- **`warehouse-lineage --columns-out FILE --tables-out FILE`** also writes the rows to CSV or JSON files.
- **`model-costs` lists the jobs that no table is charged for,** the most expensive first (`--unattributed-jobs N`).

### Changed

- **More answers say why.** `eval`, `sample-data`, `join-order`, `key-check-sql`, `ties` and `incremental` name the construct or the argument that stopped them. A candidate of `optimize` that is not proven has a `reason`, and a contract of `contracts-check` whose query failed has a `detail`. `format` counts `unparsed_statements` and gives the line of a file that it skipped.
- Errors in the JSON files of `measured-savings --changes` and `semantic-coverage` give the line and column, or the number of the record.

### Fixed

- `prove-models` no longer reports two models as different when the column list of a model they read is only partly known.
- `types --project` and `check --project` use a `--schema` entry that leaves out the Google Cloud project of a table.
- `incremental` no longer panics on a model that reads no table.

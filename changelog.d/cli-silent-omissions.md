### Fixed

- **`reduce` keeps the unit test of a table it keeps.** It proposed to delete every `type: "test"` file. The test of a table that goes still goes, and a note names a test whose `input` rows are for such a table.
- **`measured-savings` compares only days that the job history covers.** A window longer than the history divided by the missing days too. `jobs.counted` no longer counts jobs without a value for `--unit`.
- **Cost estimates read time zones, arrays and deleted tables correctly.** A timestamp such as `2026-01-02 23:00:00-08` counted for the wrong UTC day. `FROM orders o, o.items` counted `o.items` as a table. The `TABLE_STORAGE` row of a deleted table replaced the size of the new table with its name.
- **`join-order` refuses statistics that lack a table of the query.** It planned with 0 rows. `filters_not_read` names the tables whose filters it could not run.
- **`boundary` and `shared-core` say when they stop at a limit.** `boundary` reads 200 files of a consumer, and `shared-core` tries the prover on 60 rewrites.
- **The JavaScript methods `.uniqueKey()`, `.assertions()` and `.bigquery()` are read.** A model written with them had no key, checks or partitioning.
- **`definition-conflicts` and `project-checks` leave unit tests out.**
- **The check query of `infer-schema` works for `events_*` tables.** It looked for a table with that literal name.
- **OpenMetadata lineage from a table to a dashboard through a data model is imported.**
- **`rename-asset` renames a table in the unit tests that name it.** It left `dataset: "orders"` and `input "orders"` as they were, without a word.
- **A Dataform 3 `actions.yaml` is reported as not read.** Its models were silently read as plain queries without names or dependencies. Give the compiled graph (`--compiled`) for such a project.

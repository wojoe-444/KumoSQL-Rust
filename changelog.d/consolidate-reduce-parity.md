### New

- **`consolidate --admit execution`.** A fold whose proof rests on stable-per-query calls (`CURRENT_DATE()`, `CURRENT_TIMESTAMP()`, `SESSION_USER()`) or on float aggregation order is admitted, as `reduce` and `minimize` admit it; the premise is listed in `assumptions` and as an `authorized_premise` reason. Also `ConsolidateOptions::admit_execution`, `ProveModelsOptions::admit_execution` and Python `consolidate(admit="execution")`.
- **`consolidate --migrate-assertions`.** The inline `assertions` of each folded table are settled as `reduce --migrate-assertions` settles them (`migrated_assertions`: subsumed by the target, moved into its config, or into a proposed standalone assertion file listed in `assertion_files`), and each standalone assertion that reads a folded table is rewritten to read what the folded tables read. Every move is proved; nothing is written.
- **`consolidate --usage FILE` and `--allow-delete TABLE`.** A folded table that a usage export names (also the `usage` key of `kumosql.yaml`) is refused with `externally_consumed` unless `--allow-delete` names it; allowed ones are listed in `externally_consumed`.
- **`kumosql_api::consolidate_with`** takes these options (`ConsolidateFollowUpArgs`).

### Changed

- **A standalone assertion no longer blocks `consolidate`.** As in `reduce`, an assertion is not a reader: a fold is no longer refused with `still_read_outside` only because a standalone assertion checks a folded table. Such assertions are listed in `assertion_readers` (dropped, or migrated with `--migrate-assertions`). A table that only assertions read is refused as `unreferenced_table`.
- **`consolidate` lists dropped assertions structurally.** The inline checks of the folded tables are listed in `dropped_assertions` (one entry per check), beside the existing note.
- **`kumosql.yaml` `usage` now also applies to `consolidate`.** With `usage` configured, a fold of a table an export names is refused unless `--allow-delete` names it.
